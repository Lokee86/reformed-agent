//! Cron scheduler engine.
//!
//! The `CronScheduler` manages the lifecycle of cron jobs: creation, listing,
//! updating, pausing, resuming, removal, and execution. It runs a background
//! loop that polls for due jobs (default every 60s, overridable via
//! `HERMES_CRON_TICK_SECS`) and dispatches them to the `CronRunner`.

use std::collections::HashMap;
use std::sync::Arc;

use hermes_core::{AgentResult, MessageRole};
use jiff::Timestamp;
use tokio::sync::{broadcast, Mutex, Notify};
use tokio::time::{self, Duration};

use crate::chronos::ChronosNasCronProvider;
use crate::completion::CronCompletionEvent;
use crate::job::{CronJob, JobStatus};
use crate::persistence::JobPersistence;
use crate::runner::CronRunner;

mod coordination;
use coordination::{save_revision, snapshot, store_lock, RunLease, Running};

/// Background poll interval for due jobs. Default **60** seconds.
///
/// Override with **`HERMES_CRON_TICK_SECS`** (integer **1–300**) for integration tests
/// or local debugging; values outside the range are clamped.
fn cron_poll_interval() -> Duration {
    let secs = std::env::var("HERMES_CRON_TICK_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(60)
        .clamp(1, 300);
    Duration::from_secs(secs)
}

const MAX_CONTEXT_CHARS: usize = 8_000;
const MAX_STORED_OUTPUT_CHARS: usize = 32_000;

#[async_trait::async_trait]
trait CronJobExecutor: Send + Sync {
    async fn run_job(&self, job: &CronJob, run_id: &str) -> Result<AgentResult, CronError>;
    async fn deliver_error(
        &self,
        job: &CronJob,
        run_id: &str,
        error_text: &str,
        deliver: &crate::job::DeliverConfig,
        owner: &crate::owner::CronJobOwner,
    ) -> Result<(), CronError>;
}

#[async_trait::async_trait]
impl CronJobExecutor for CronRunner {
    async fn run_job(&self, job: &CronJob, run_id: &str) -> Result<AgentResult, CronError> {
        CronRunner::run_job_with_run_id(self, job, run_id).await
    }

    async fn deliver_error(
        &self,
        job: &CronJob,
        run_id: &str,
        error_text: &str,
        deliver: &crate::job::DeliverConfig,
        owner: &crate::owner::CronJobOwner,
    ) -> Result<(), CronError> {
        CronRunner::deliver_error(self, job, run_id, error_text, deliver, Some(owner)).await
    }
}

#[async_trait::async_trait]
pub trait ManagedCronProvider: Send + Sync {
    fn name(&self) -> &'static str;
    fn is_available(&self) -> bool;
    async fn reconcile(&self, jobs: Vec<CronJob>) -> Result<(), CronError>;
    async fn cancel(&self, job_id: &str) -> Result<(), CronError>;
}

struct ScheduledCronRun {
    lease: RunLease,
    job: CronJob,
    runnable_job: CronJob,
}

struct ScheduledJobFinishContext {
    jobs: Arc<Mutex<HashMap<String, CronJob>>>,
    persistence: Arc<dyn JobPersistence>,
    completion_tx: Option<broadcast::Sender<CronCompletionEvent>>,
    runner: Arc<dyn CronJobExecutor>,
    managed_provider: Option<Arc<dyn ManagedCronProvider>>,
    provider_sync_lock: Arc<Mutex<()>>,
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect::<String>() + "…"
}

fn latest_assistant_output(result: &AgentResult) -> Option<String> {
    result.messages.iter().rev().find_map(|m| {
        if m.role == MessageRole::Assistant {
            m.content.clone().and_then(|c| {
                let trimmed = c.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            })
        } else {
            None
        }
    })
}

fn is_valid_context_job_ref(job_id: &str) -> bool {
    !job_id.is_empty()
        && job_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn build_context_prefix_for_job(job: &CronJob, jobs: &HashMap<String, CronJob>) -> Option<String> {
    let context_refs = job.context_from.as_ref()?;

    let mut sections = Vec::new();
    for source_job_id in context_refs {
        if !is_valid_context_job_ref(source_job_id) {
            tracing::warn!("context_from: skipping invalid job_id {:?}", source_job_id);
            continue;
        }
        let Some(source_job) = jobs.get(source_job_id) else {
            continue;
        };
        let Some(latest_output) = source_job
            .last_output
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let mut output = latest_output.to_string();
        if output.chars().count() > MAX_CONTEXT_CHARS {
            output = format!(
                "{}\n\n[... output truncated ...]",
                truncate_chars(latest_output, MAX_CONTEXT_CHARS)
            );
        }

        sections.push(format!(
            "## Output from job '{}'\nThe following is the most recent output from a preceding cron job. Use it as context for your analysis.\n\n```\n{}\n```",
            source_job_id, output
        ));
    }

    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

// ---------------------------------------------------------------------------
// CronError
// ---------------------------------------------------------------------------

/// Errors that can occur during cron scheduler operations.
#[derive(Debug, thiserror::Error)]
pub enum CronError {
    #[error("Job not found: {0}")]
    JobNotFound(String),

    #[error("Invalid job: {0}")]
    InvalidJob(String),

    #[error("Job already exists: {0}")]
    JobAlreadyExists(String),

    #[error("Job is paused: {0}")]
    JobPaused(String),

    #[error("Job is completed: {0}")]
    JobCompleted(String),

    #[error("Agent error: {0}")]
    Agent(#[from] hermes_core::AgentError),

    #[error("Persistence error: {0}")]
    Persistence(String),

    #[error("Delivery error: {0}")]
    Delivery(String),

    #[error("Scheduler error: {0}")]
    Scheduler(String),
}

// ---------------------------------------------------------------------------
// CronScheduler
// ---------------------------------------------------------------------------

/// The cron scheduler manages cron jobs and runs a background loop that
/// dispatches due jobs to the runner.
#[derive(Clone)]
pub struct CronScheduler {
    /// In-memory job store.
    jobs: Arc<Mutex<HashMap<String, CronJob>>>,
    /// Persistence backend.
    persistence: Arc<dyn JobPersistence>,
    /// Job runner.
    runner: Arc<dyn CronJobExecutor>,
    /// Optional concrete runner used for startup durable Inbox replay.
    inbox_replayer: Option<Arc<CronRunner>>,
    /// Optional broadcast of job completion (e.g. gateway HTTP webhooks).
    completion_tx: Option<broadcast::Sender<CronCompletionEvent>>,
    /// Notification handle to stop the scheduler loop.
    stop_notify: Arc<Notify>,
    /// Whether the scheduler loop is running.
    running: Arc<Mutex<bool>>,
    /// Job IDs currently executing. Due ticks skip these instead of queuing
    /// duplicate runs behind a long task.
    running_job_ids: Running,
    /// Jobs with per-run process-global context (currently workdir) are
    /// serialized without blocking the scheduler tick.
    sequential_run_lock: Arc<Mutex<()>>,
    /// Optional externally managed one-shot provider for hosted scale-to-zero.
    managed_provider: Option<Arc<dyn ManagedCronProvider>>,
    /// Serialises managed-provider reconcile and cancel calls so stale
    /// snapshots cannot overwrite newer scheduler state.
    provider_sync_lock: Arc<Mutex<()>>,
}

impl CronScheduler {
    /// Create a new cron scheduler.
    pub fn new(persistence: Arc<dyn JobPersistence>, runner: Arc<CronRunner>) -> Self {
        let mut sched = Self::new_with_executor(persistence, runner.clone());
        sched.inbox_replayer = Some(runner);
        sched
    }

    fn new_with_executor(
        persistence: Arc<dyn JobPersistence>,
        runner: Arc<dyn CronJobExecutor>,
    ) -> Self {
        let chronos = ChronosNasCronProvider::from_environment();
        let managed_provider = chronos
            .config()
            .provider_enabled()
            .then(|| Arc::new(chronos) as Arc<dyn ManagedCronProvider>);
        Self::new_with_executor_and_managed_provider(persistence, runner, managed_provider)
    }

    fn new_with_executor_and_managed_provider(
        persistence: Arc<dyn JobPersistence>,
        runner: Arc<dyn CronJobExecutor>,
        managed_provider: Option<Arc<dyn ManagedCronProvider>>,
    ) -> Self {
        Self {
            jobs: Arc::new(Mutex::new(HashMap::new())),
            persistence,
            runner,
            inbox_replayer: None,
            completion_tx: None,
            stop_notify: Arc::new(Notify::new()),
            running: Arc::new(Mutex::new(false)),
            running_job_ids: Running::default(),
            sequential_run_lock: Arc::new(Mutex::new(())),
            managed_provider,
            provider_sync_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Receive [`CronCompletionEvent`] on every finished run (scheduled or manual).
    pub fn set_completion_broadcast(&mut self, tx: broadcast::Sender<CronCompletionEvent>) {
        self.completion_tx = Some(tx);
    }

    pub fn set_managed_provider(&mut self, provider: Arc<dyn ManagedCronProvider>) {
        self.managed_provider = Some(provider);
    }

    fn managed_provider_if_available(&self) -> Option<Arc<dyn ManagedCronProvider>> {
        self.managed_provider
            .as_ref()
            .filter(|provider| provider.is_available())
            .cloned()
    }

    async fn reconcile_managed_provider(&self) {
        // Startup has no caller to report to. The sync logs any failure.
        let _ = self.sync_provider(None).await;
    }

    async fn sync_after_commit(&self, id: &str, cancel: bool) -> Result<(), CronError> {
        self.sync_provider(cancel.then_some(id)).await.map_err(|err| {
            CronError::Scheduler(format!(
                "Change to cron job '{id}' saved locally but managed scheduling could not sync: {err}"
            ))
        })
    }

    async fn sync_provider(&self, cancel: Option<&str>) -> Result<(), CronError> {
        if let Some(provider) = self.managed_provider_if_available() {
            Self::sync_provider_from_parts(
                provider.as_ref(),
                &self.provider_sync_lock,
                &self.jobs,
                self.persistence.as_ref(),
                cancel,
            )
            .await?;
        }
        Ok(())
    }

    async fn sync_provider_from_parts(
        provider: &dyn ManagedCronProvider,
        local: &Mutex<()>,
        jobs: &Mutex<HashMap<String, CronJob>>,
        store: &dyn JobPersistence,
        cancel: Option<&str>,
    ) -> Result<(), CronError> {
        let sync = async {
            let _local = local.lock().await;
            // Order provider calls across processes without holding the job
            // store lock during a potentially slow external operation.
            let _provider = store_lock(store, "provider.lock").await?;
            let current = snapshot(jobs, store, false).await?;
            let outcome = if let Some(id) = cancel {
                let active = current
                    .get(id)
                    .is_some_and(|j| j.status == JobStatus::Active);
                drop(current);
                if active {
                    return Ok(());
                }
                provider.cancel(id).await
            } else {
                let records = current.values().cloned().collect();
                drop(current);
                provider.reconcile(records).await
            };
            // Provider rejection has always been best effort. Failure to read the
            // committed state before making the request must reach the writer.
            let provider = provider.name();
            if let Err(err) = outcome {
                tracing::warn!(provider, error=%err, "managed cron synchronisation failed");
            } else if cancel.is_none() {
                tracing::info!(provider, "managed cron schedules reconciled");
            }
            Ok(())
        };
        sync.await.inspect_err(|err| {
            tracing::warn!(provider=provider.name(), error=%err, "could not prepare managed cron synchronisation");
        })
    }

    fn emit_completion(
        tx: &Option<broadcast::Sender<CronCompletionEvent>>,
        job: &CronJob,
        trigger: &'static str,
        outcome: Result<&AgentResult, String>,
    ) {
        let Some(sender) = tx else {
            return;
        };
        let ev = CronCompletionEvent::new(job, trigger, outcome);
        if let Err(e) = sender.send(ev) {
            tracing::debug!("cron completion broadcast dropped: {}", e);
        }
    }

    fn requires_sequential_run(job: &CronJob) -> bool {
        job.workdir
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    }

    async fn execute_with_optional_sequential_guard(
        runner: Arc<dyn CronJobExecutor>,
        sequential_run_lock: Arc<Mutex<()>>,
        job: CronJob,
        run_id: &str,
    ) -> Result<AgentResult, CronError> {
        if Self::requires_sequential_run(&job) {
            let _guard = sequential_run_lock.lock().await;
            runner.run_job(&job, run_id).await
        } else {
            runner.run_job(&job, run_id).await
        }
    }

    fn scheduled_run_id(job: &CronJob, scheduled_at: Timestamp) -> String {
        format!(
            "sched-{}-{}",
            job.run_count.saturating_add(1),
            scheduled_at.as_second()
        )
    }

    async fn recover_pending_inbox_publications(&self) {
        let Some(ref runner) = self.inbox_replayer else {
            return;
        };
        match runner.replay_pending_inbox() {
            Ok(0) => {}
            Ok(replayed) => {
                let msg = format!(
                    "replayed {replayed} pending durable cron inbox publications on startup"
                );
                tracing::info!("{msg}");
            }
            Err(err) => {
                let msg = format!(
                    "failed to replay pending durable cron inbox publications on startup: {err}"
                );
                tracing::warn!("{msg}");
            }
        }
    }

    async fn current_jobs(&self) -> Result<coordination::Snapshot<'_>, CronError> {
        snapshot(&self.jobs, self.persistence.as_ref(), false).await
    }

    async fn deliver_job_error(
        runner: &Arc<dyn CronJobExecutor>,
        job: &CronJob,
        run_id: &str,
        error_text: &str,
    ) {
        let Some(ref deliver) = job.deliver else {
            return;
        };
        let validated_owner = match crate::owner::validate_owner_for_delivery(
            job.owner.as_ref(),
            deliver,
        ) {
            Ok(owner) => owner,
            Err(owner_err) => {
                let msg = format!(
                    "Cron job '{}' skipped error delivery due to invalid owner/delivery boundary: {}",
                    job.id, owner_err
                );
                tracing::warn!("{msg}");
                return;
            }
        };
        if let Err(deliver_err) = runner
            .deliver_error(job, run_id, error_text, deliver, validated_owner)
            .await
        {
            let msg = format!(
                "Cron job '{}' failed to deliver error alert: {}",
                job.id, deliver_err
            );
            tracing::warn!("{msg}");
        }
    }

    async fn finish_scheduled_job(
        ctx: ScheduledJobFinishContext,
        job: CronJob,
        scheduled_at: Timestamp,
        run_id: &str,
        run_result: Result<AgentResult, CronError>,
    ) {
        let execution_output = match run_result {
            Ok(result) => {
                tracing::info!(
                    "Cron job '{}' completed successfully (turns: {})",
                    job.id,
                    result.total_turns
                );
                Self::emit_completion(&ctx.completion_tx, &job, "schedule", Ok(&result));
                Some(
                    latest_assistant_output(&result)
                        .map(|s| truncate_chars(&s, MAX_STORED_OUTPUT_CHARS)),
                )
            }
            Err(CronError::Delivery(e)) => {
                let msg = format!(
                    "Cron job '{}' execution succeeded but delivery failed (run_id={}): {}",
                    job.id, run_id, e
                );
                tracing::warn!("{msg}");
                Self::emit_completion(&ctx.completion_tx, &job, "schedule", Err(e));
                None
            }
            Err(e) => {
                tracing::error!("Cron job '{}' failed: {}", job.id, e);
                Self::deliver_job_error(&ctx.runner, &job, run_id, &e.to_string()).await;
                Self::emit_completion(&ctx.completion_tx, &job, "schedule", Err(e.to_string()));
                None
            }
        };

        {
            let mut guard = match snapshot(&ctx.jobs, ctx.persistence.as_ref(), false).await {
                Ok(guard) => guard,
                Err(error) => {
                    tracing::error!(%error, job_id=%job.id, "failed to reload cron job at completion");
                    return;
                }
            };
            let Some(stored) = guard.get_mut(&job.id) else {
                return;
            };
            if stored.created_at != job.created_at || stored.scheduled_claim != job.scheduled_claim
            {
                return;
            }
            let mut completed = stored.clone();
            completed.scheduled_claim = None;
            // Completion only consumes the occurrence admitted by this run.
            let edited_next = completed.next_run;
            let rescheduled = edited_next != job.next_run;
            match execution_output {
                Some(last_output) => {
                    completed.mark_executed(scheduled_at);
                    if rescheduled && completed.status != JobStatus::Completed {
                        completed.next_run = edited_next;
                    }
                    completed.last_output = last_output;
                }
                None => {
                    if !rescheduled && completed.status == JobStatus::Active {
                        completed.mark_failed();
                    }
                }
            }
            // Keep removal ordered after this save so it cannot be undone by completion.
            if let Err(e) = save_revision(ctx.persistence.as_ref(), &mut completed).await {
                tracing::error!("Failed to persist job '{}': {}", job.id, e);
                // A durable claim must survive a failed save in the fallback cache too.
                // Uncoordinated stores rely on the local update to avoid redispatch.
                if stored.scheduled_claim.is_some() {
                    return;
                }
            }
            *stored = completed;
        }

        if let Some(provider) = ctx
            .managed_provider
            .filter(|provider| provider.is_available())
        {
            let _ = Self::sync_provider_from_parts(
                provider.as_ref(),
                &ctx.provider_sync_lock,
                &ctx.jobs,
                ctx.persistence.as_ref(),
                None,
            )
            .await;
        }
    }

    async fn collect_due_runs(
        jobs: &Mutex<HashMap<String, CronJob>>,
        running: &Running,
        store: &dyn JobPersistence,
        now: Timestamp,
    ) -> Result<Vec<ScheduledCronRun>, CronError> {
        let mut guard = snapshot(jobs, store, false).await?;
        let mut due = Vec::new();
        for job in guard.values_mut().filter(|job| job.is_due(now)) {
            let lease = match RunLease::scheduled(running, store, job).await {
                Ok(Some(lease)) => lease,
                Ok(None) => continue,
                Err(error) => {
                    tracing::error!(%error, job_id = %job.id, "could not claim scheduled job");
                    continue;
                }
            };
            due.push(ScheduledCronRun {
                job: job.clone(),
                runnable_job: job.clone(),
                lease,
            });
        }
        for run in &mut due {
            if let Some(prefix) = build_context_prefix_for_job(&run.job, &guard) {
                run.runnable_job.prompt = format!("{}\n\n{}", prefix, run.job.prompt);
            }
        }
        Ok(due)
    }

    async fn tick_due_jobs_from_parts(
        jobs: Arc<Mutex<HashMap<String, CronJob>>>,
        runner: Arc<dyn CronJobExecutor>,
        persistence: Arc<dyn JobPersistence>,
        completion_tx: Option<broadcast::Sender<CronCompletionEvent>>,
        running_job_ids: Running,
        sequential_run_lock: Arc<Mutex<()>>,
        provider_sync_lock: Arc<Mutex<()>>,
    ) -> usize {
        let now = Timestamp::now();
        let due_jobs = match Self::collect_due_runs(
            &jobs,
            &running_job_ids,
            persistence.as_ref(),
            now,
        )
        .await
        {
            Ok(runs) => runs,
            Err(error) => {
                tracing::error!(%error, "skipping cron tick after storage error");
                return 0;
            }
        };
        let dispatched = due_jobs.len();

        for due_run in due_jobs {
            let job_label = due_run.job.name.as_deref().unwrap_or(&due_run.job.id);
            tracing::info!("Dispatching cron job '{}' ({})", job_label, due_run.job.id);

            let jobs = jobs.clone();
            let runner = runner.clone();
            let persistence = persistence.clone();
            let completion_tx = completion_tx.clone();
            let sequential_run_lock = sequential_run_lock.clone();
            let provider_sync_lock = provider_sync_lock.clone();

            tokio::spawn(async move {
                let job = due_run.job;
                let runnable_job = due_run.runnable_job;
                let finish_ctx = ScheduledJobFinishContext {
                    jobs,
                    persistence,
                    completion_tx,
                    runner: runner.clone(),
                    managed_provider: None,
                    provider_sync_lock,
                };
                let run_id = Self::scheduled_run_id(&job, now);
                let run_result = Self::execute_with_optional_sequential_guard(
                    runner.clone(),
                    sequential_run_lock,
                    runnable_job,
                    &run_id,
                )
                .await;

                Self::finish_scheduled_job(finish_ctx, job, now, &run_id, run_result).await;
                drop(due_run.lease);
            });
        }

        dispatched
    }

    /// Load persisted jobs into the scheduler.
    ///
    /// Call this before `start()` to re-register jobs from the previous session.
    pub async fn load_persisted_jobs(&self) -> Result<(), CronError> {
        let guard = snapshot(&self.jobs, self.persistence.as_ref(), true).await?;
        tracing::info!("Loaded {} persisted cron jobs", guard.len());
        Ok(())
    }

    /// Start the scheduler loop in the background.
    ///
    /// The loop sleeps (see [`cron_poll_interval`]) then dispatches due jobs.
    /// Returns immediately; the loop runs as a spawned tokio task.
    pub async fn start(&self) {
        let mut running = self.running.lock().await;
        if *running {
            tracing::warn!("Scheduler is already running");
            return;
        }
        *running = true;
        drop(running);

        tracing::info!("Starting cron scheduler");
        self.recover_pending_inbox_publications().await;

        let jobs = self.jobs.clone();
        let runner = self.runner.clone();
        let persistence = self.persistence.clone();
        let completion_tx = self.completion_tx.clone();
        let stop_notify = self.stop_notify.clone();
        let running_flag = self.running.clone();
        let running_job_ids = self.running_job_ids.clone();
        let sequential_run_lock = self.sequential_run_lock.clone();
        let provider_sync_lock = self.provider_sync_lock.clone();

        if self.managed_provider_if_available().is_some() {
            self.reconcile_managed_provider().await;
            return;
        }

        tokio::spawn(async move {
            loop {
                // Check if we should stop
                if !*running_flag.lock().await {
                    break;
                }

                // Wait for next poll tick or stop signal
                tokio::select! {
                    _ = time::sleep(cron_poll_interval()) => {
                        // Tick: check for due jobs
                    }
                    _ = stop_notify.notified() => {
                        tracing::info!("Scheduler received stop signal");
                        break;
                    }
                }

                Self::tick_due_jobs_from_parts(
                    jobs.clone(),
                    runner.clone(),
                    persistence.clone(),
                    completion_tx.clone(),
                    running_job_ids.clone(),
                    sequential_run_lock.clone(),
                    provider_sync_lock.clone(),
                )
                .await;
            }

            tracing::info!("Scheduler loop exited");
        });
    }

    /// Dispatch currently due jobs without waiting for them to complete.
    ///
    /// Due jobs are marked in-flight before their background task is spawned, so
    /// later ticks do not enqueue duplicate runs while a prior invocation is
    /// still active.
    pub async fn tick_due_jobs(&self) -> usize {
        Self::tick_due_jobs_from_parts(
            self.jobs.clone(),
            self.runner.clone(),
            self.persistence.clone(),
            self.completion_tx.clone(),
            self.running_job_ids.clone(),
            self.sequential_run_lock.clone(),
            self.provider_sync_lock.clone(),
        )
        .await
    }

    /// Stop the scheduler loop.
    pub async fn stop(&self) {
        let mut running = self.running.lock().await;
        if !*running {
            tracing::warn!("Scheduler is not running");
            return;
        }
        *running = false;
        drop(running);

        self.stop_notify.notify_waiters();
        tracing::info!("Cron scheduler stopped");
    }

    /// Check if the scheduler is currently running.
    pub async fn is_running(&self) -> bool {
        *self.running.lock().await
    }

    /// Create a new cron job.
    ///
    /// Validates the job, generates a UUID if needed, computes the next run
    /// time, persists it, and registers it in memory.
    pub async fn create_job(&self, mut job: CronJob) -> Result<String, CronError> {
        job.normalize_paths().map_err(CronError::InvalidJob)?;
        // Validate
        job.validate().map_err(CronError::InvalidJob)?;
        crate::lifecycle_guard::check_job(&job)?;

        // Generate UUID if empty
        if job.id.is_empty() {
            job.id = uuid::Uuid::new_v4().to_string();
        }

        let id = job.id.clone();
        let schedule = job.schedule.clone();

        let mut guard = self.current_jobs().await?;
        if guard.contains_key(&id) {
            return Err(CronError::JobAlreadyExists(id));
        }
        // Do not reuse an ID while a removed job is still finishing.
        let lease = RunLease::claim(&self.running_job_ids, self.persistence.as_ref(), &id)
            .await?
            .ok_or_else(|| CronError::JobAlreadyExists(id.clone()))?;
        job.scheduled_claim = None;
        // A removed job can be recreated from the original request, including
        // its ID and timestamp. Start a new revision range with 48 random bits
        // so edits of the previous job are stale, even on a coarse clock.
        job.revision = uuid::Uuid::new_v4().as_u64_pair().0 >> 16;

        // Compute next_run if not set
        if job.next_run.is_none() && job.status == JobStatus::Active {
            job.next_run = job.compute_next_run(Timestamp::now());
        }

        // Persist
        save_revision(self.persistence.as_ref(), &mut job).await?;

        guard.insert(id.clone(), job);
        drop(lease);
        drop(guard);

        tracing::info!("Created cron job '{}' ({})", id, schedule);
        self.sync_after_commit(&id, false).await?;
        Ok(id)
    }

    /// List all registered cron jobs.
    pub async fn list_jobs(&self) -> Vec<CronJob> {
        match self.current_jobs().await {
            Ok(guard) => guard.values().cloned().collect(),
            Err(error) => {
                tracing::warn!(%error,"could not refresh cron job list");
                self.jobs.lock().await.values().cloned().collect()
            }
        }
    }

    /// Get a specific job by ID.
    pub async fn get_job(&self, id: &str) -> Option<CronJob> {
        match self.current_jobs().await {
            Ok(guard) => guard.get(id).cloned(),
            Err(error) => {
                tracing::warn!(%error,"could not refresh cron job");
                self.jobs.lock().await.get(id).cloned()
            }
        }
    }

    /// Update an existing cron job.
    pub async fn update_job(&self, id: &str, mut updated: CronJob) -> Result<(), CronError> {
        updated.normalize_paths().map_err(CronError::InvalidJob)?;
        // Validate the updated job
        updated.validate().map_err(CronError::InvalidJob)?;
        crate::lifecycle_guard::check_job(&updated)?;

        let mut guard = self.current_jobs().await?;
        let existing = guard
            .get(id)
            .ok_or_else(|| CronError::JobNotFound(id.to_string()))?;
        crate::owner::validate_owner_update(existing.owner.as_ref(), updated.owner.as_ref())?;

        // Ensure the ID stays consistent
        let mut job = updated;
        job.id = id.to_string();

        if job.revision != existing.revision
            || job.created_at != existing.created_at
            || job.last_run != existing.last_run
            || job.run_count != existing.run_count
        {
            return Err(CronError::InvalidJob(
                "job changed since it was read; reload before editing".into(),
            ));
        }
        job.scheduled_claim = existing.scheduled_claim;
        if existing.status == JobStatus::Failed && job.next_run != existing.next_run {
            // Older failures have no claim. Keep their due time before replacing it.
            job.scheduled_claim = job.scheduled_claim.or(existing.next_run);
        }
        if (job.status == JobStatus::Active && job.next_run.is_none())
            || (matches!(job.status, JobStatus::Active | JobStatus::Paused)
                && job.schedule != existing.schedule)
        {
            job.next_run = job.compute_next_run(Timestamp::now());
        }

        // Persist
        save_revision(self.persistence.as_ref(), &mut job).await?;

        guard.insert(id.to_string(), job);
        drop(guard);
        self.sync_after_commit(id, false).await
    }

    /// Pause a cron job.
    pub async fn pause_job(&self, id: &str) -> Result<(), CronError> {
        let mut guard = self.current_jobs().await?;
        let job = guard
            .get_mut(id)
            .ok_or_else(|| CronError::JobNotFound(id.to_string()))?;

        if job.status == JobStatus::Paused {
            return Err(CronError::JobPaused(id.to_string()));
        }
        if job.status == JobStatus::Completed {
            return Err(CronError::JobCompleted(id.to_string()));
        }

        let mut updated = job.clone();
        updated.status = JobStatus::Paused;

        // Persist the change while holding the job lock so concurrent removal or
        // updates cannot interleave stale state.
        save_revision(self.persistence.as_ref(), &mut updated).await?;

        *job = updated;
        drop(guard);

        tracing::info!("Paused cron job '{}'", id);
        self.sync_after_commit(id, true).await
    }

    /// Resume a paused cron job.
    pub async fn resume_job(&self, id: &str) -> Result<(), CronError> {
        let mut guard = self.current_jobs().await?;
        let job = guard
            .get_mut(id)
            .ok_or_else(|| CronError::JobNotFound(id.to_string()))?;

        if job.status != JobStatus::Paused {
            return Err(CronError::Scheduler(format!(
                "Job '{}' is not paused (status: {})",
                id, job.status
            )));
        }

        let mut updated = job.clone();
        updated.status = JobStatus::Active;
        updated.next_run = updated.compute_next_run(Timestamp::now());

        // Persist the change while holding the job lock so concurrent removal or
        // updates cannot interleave stale state.
        save_revision(self.persistence.as_ref(), &mut updated).await?;

        *job = updated;
        drop(guard);

        tracing::info!("Resumed cron job '{}'", id);
        self.sync_after_commit(id, false).await
    }

    /// Remove a cron job.
    pub async fn remove_job(&self, id: &str) -> Result<(), CronError> {
        let mut guard = self.current_jobs().await?;
        if !guard.contains_key(id) {
            return Err(CronError::JobNotFound(id.to_string()));
        }

        // Delete from persistence
        self.persistence
            .delete_job(id)
            .await
            .map_err(|e| CronError::Persistence(e.to_string()))?;
        guard.remove(id);
        drop(guard);

        tracing::info!("Removed cron job '{}'", id);
        self.sync_after_commit(id, true).await
    }

    /// Manually trigger a cron job to run immediately.
    ///
    /// The job is executed regardless of its schedule or status (except
    /// Completed jobs). The run count is not incremented for manual triggers.
    pub async fn run_job(&self, id: &str) -> Result<AgentResult, CronError> {
        let (job, runnable_job, lease) = {
            let guard = self.current_jobs().await?;
            let job = guard
                .get(id)
                .cloned()
                .ok_or_else(|| CronError::JobNotFound(id.to_string()))?;
            let mut runnable_job = job.clone();
            if let Some(ctx_prefix) = build_context_prefix_for_job(&runnable_job, &guard) {
                runnable_job.prompt = format!("{}\n\n{}", ctx_prefix, runnable_job.prompt);
            }
            if job.status == JobStatus::Completed {
                return Err(CronError::JobCompleted(id.to_string()));
            }
            let lease = RunLease::claim(&self.running_job_ids, self.persistence.as_ref(), id)
                .await?
                .ok_or_else(|| CronError::Scheduler(format!("Job already running: {id}")))?;
            (job, runnable_job, lease)
        };

        // Once admitted, run through persistence even if the requesting UI
        // disconnects. Dropping its waiter cannot release a live job's lease.
        let scheduler = self.clone();
        tokio::spawn(async move { scheduler.execute_manual(job, runnable_job, lease).await })
            .await
            .map_err(|error| CronError::Scheduler(format!("manual job stopped: {error}")))?
    }

    async fn execute_manual(
        &self,
        job: CronJob,
        runnable_job: CronJob,
        _lease: RunLease,
    ) -> Result<AgentResult, CronError> {
        let id = job.id.as_str();
        tracing::info!("Manually triggering cron job '{}'", id);
        let run_id = format!("manual-{}", uuid::Uuid::new_v4());
        let run_result = Self::execute_with_optional_sequential_guard(
            self.runner.clone(),
            self.sequential_run_lock.clone(),
            runnable_job,
            &run_id,
        )
        .await;
        match &run_result {
            Ok(result) => Self::emit_completion(&self.completion_tx, &job, "manual", Ok(result)),
            Err(CronError::Delivery(e)) => {
                let msg = format!(
                    "Cron job '{}' execution succeeded but delivery failed (run_id={}): {}",
                    job.id, run_id, e
                );
                tracing::warn!("{msg}");
                Self::emit_completion(&self.completion_tx, &job, "manual", Err(e.clone()));
            }
            Err(e) => {
                Self::deliver_job_error(&self.runner, &job, &run_id, &e.to_string()).await;
                Self::emit_completion(&self.completion_tx, &job, "manual", Err(e.to_string()));
                return run_result;
            }
        }

        let mut guard = self.current_jobs().await?;
        let mut recovered = false;
        if let Some(current) = guard.get(id).filter(|j| j.created_at == job.created_at) {
            let now = Timestamp::now();
            let mut updated = current.clone();
            updated.last_run = Some(now);
            // Delivery failure records this execution without attributing a
            // previous run's output to it.
            updated.last_output = run_result
                .as_ref()
                .ok()
                .and_then(latest_assistant_output)
                .map(|s| truncate_chars(&s, MAX_STORED_OUTPUT_CHARS));
            if run_result.is_ok() {
                let consumed = match updated.scheduled_claim.take() {
                    Some(due) => Some(due) == updated.next_run,
                    None => job.status == JobStatus::Failed && job.next_run == updated.next_run,
                };
                if consumed {
                    updated.next_run = match updated.status {
                        JobStatus::Completed => None,
                        _ => updated.compute_next_run(now),
                    };
                }
                if (job.status == JobStatus::Failed && updated.status == JobStatus::Failed)
                    || (consumed && updated.status == JobStatus::Active)
                {
                    updated.status = if updated.next_run.is_some() {
                        JobStatus::Active
                    } else {
                        JobStatus::Completed
                    };
                    recovered = true;
                }
            }
            save_revision(self.persistence.as_ref(), &mut updated).await?;
            guard.insert(id.to_owned(), updated);
        }
        drop(guard);
        if recovered {
            self.sync_after_commit(id, false).await?;
        }
        run_result
    }

    /// Accept a managed-provider fire callback and dispatch the job in the
    /// background. Returns `Ok(false)` for duplicate or stale fires that were
    /// safely ignored.
    pub async fn fire_managed_job(
        &self,
        id: &str,
        fire_at: Option<Timestamp>,
    ) -> Result<bool, CronError> {
        let (job, runnable_job, scheduled_at, lease) = {
            let mut guard = self.current_jobs().await?;
            let job = guard
                .get_mut(id)
                .ok_or_else(|| CronError::JobNotFound(id.to_string()))?;
            if job.status != JobStatus::Active {
                return Ok(false);
            }
            if let Some(expected_fire_at) = fire_at {
                if job.next_run != Some(expected_fire_at) {
                    tracing::info!(
                        job_id = id,
                        expected = ?job.next_run,
                        received = ?expected_fire_at,
                        "ignoring stale managed cron fire"
                    );
                    return Ok(false);
                }
            }

            let Some(lease) =
                RunLease::scheduled(&self.running_job_ids, self.persistence.as_ref(), job).await?
            else {
                return Ok(false);
            };
            let job = job.clone();
            let mut runnable_job = job.clone();
            if let Some(ctx_prefix) = build_context_prefix_for_job(&runnable_job, &guard) {
                runnable_job.prompt = format!("{}\n\n{}", ctx_prefix, runnable_job.prompt);
            }
            let scheduled_at = fire_at.or(job.next_run).unwrap_or_else(Timestamp::now);
            (job, runnable_job, scheduled_at, lease)
        };

        let jobs = self.jobs.clone();
        let persistence = self.persistence.clone();
        let completion_tx = self.completion_tx.clone();
        let runner = self.runner.clone();
        let sequential_run_lock = self.sequential_run_lock.clone();
        let managed_provider = self.managed_provider.clone();
        let provider_sync_lock = self.provider_sync_lock.clone();

        tokio::spawn(async move {
            let finish_ctx = ScheduledJobFinishContext {
                jobs,
                persistence,
                completion_tx,
                runner: runner.clone(),
                managed_provider,
                provider_sync_lock,
            };
            let run_id = Self::scheduled_run_id(&job, scheduled_at);
            let run_result = Self::execute_with_optional_sequential_guard(
                runner.clone(),
                sequential_run_lock,
                runnable_job,
                &run_id,
            )
            .await;

            Self::finish_scheduled_job(finish_ctx, job, scheduled_at, &run_id, run_result).await;
            drop(lease);
        });

        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration as StdDuration;

    use hermes_core::Message;
    use jiff::SignedDuration;
    use tempfile::tempdir;
    use tokio::sync::Semaphore;
    use tokio::time::sleep;
    use tracing_subscriber::layer::SubscriberExt;

    use crate::cli_support::cron_scheduler_for_data_dir;
    use crate::job::CronJob;
    use crate::persistence::FileJobPersistence;

    include!("scheduler/completion_persistence_test.rs");
    include!("scheduler/coordination_tests.rs");
    include!("scheduler/storage_tests.rs");

    fn make_test_scheduler() -> CronScheduler {
        let dir = tempdir().expect("tempdir");
        cron_scheduler_for_data_dir(dir.path().to_path_buf())
    }

    struct BlockingTestExecutor {
        started: AtomicUsize,
        started_signal: Semaphore,
        completed: AtomicUsize,
        release: Semaphore,
        fail_delivery: bool,
        prompts: StdMutex<Vec<String>>,
    }

    impl Default for BlockingTestExecutor {
        fn default() -> Self {
            Self {
                started: AtomicUsize::new(0),
                started_signal: Semaphore::new(0),
                completed: AtomicUsize::new(0),
                release: Semaphore::new(0),
                fail_delivery: false,
                prompts: StdMutex::new(Vec::new()),
            }
        }
    }

    impl BlockingTestExecutor {
        fn record_prompt(&self, prompt: &str) {
            let mut prompts = self.prompts.lock().expect("prompts lock");
            prompts.push(prompt.to_string());
        }

        fn recorded_prompts(&self) -> Vec<String> {
            self.prompts.lock().expect("prompts lock").clone()
        }
    }

    struct RecordingManagedProvider {
        reconciles: StdMutex<Vec<Vec<String>>>,
        reconcile_signal: Semaphore,
        cancels: StdMutex<Vec<String>>,
        reject_requests: bool,
    }

    impl Default for RecordingManagedProvider {
        fn default() -> Self {
            Self {
                reconciles: StdMutex::new(Vec::new()),
                reconcile_signal: Semaphore::new(0),
                cancels: StdMutex::new(Vec::new()),
                reject_requests: false,
            }
        }
    }

    #[async_trait::async_trait]
    impl ManagedCronProvider for RecordingManagedProvider {
        fn name(&self) -> &'static str {
            "recording"
        }

        fn is_available(&self) -> bool {
            true
        }

        async fn reconcile(&self, jobs: Vec<CronJob>) -> Result<(), CronError> {
            let mut ids = jobs.into_iter().map(|job| job.id).collect::<Vec<_>>();
            ids.sort();
            self.reconciles.lock().expect("reconciles").push(ids);
            self.reconcile_signal.add_permits(1);
            if self.reject_requests {
                return Err(CronError::Scheduler(
                    "fixture provider failed to respond".into(),
                ));
            }
            Ok(())
        }

        async fn cancel(&self, job_id: &str) -> Result<(), CronError> {
            self.cancels
                .lock()
                .expect("cancels")
                .push(job_id.to_string());
            if self.reject_requests {
                return Err(CronError::Scheduler(
                    "fixture provider failed to respond".into(),
                ));
            }
            Ok(())
        }
    }

    impl RecordingManagedProvider {
        fn reconcile_count(&self) -> usize {
            self.reconciles.lock().expect("reconciles").len()
        }

        fn cancels(&self) -> Vec<String> {
            self.cancels.lock().expect("cancels").clone()
        }
    }

    struct ManagedProviderEvents(Arc<StdMutex<Vec<tracing::Level>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ManagedProviderEvents {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let metadata = event.metadata();
            if metadata.target() == "hermes_cron::scheduler"
                && metadata.fields().field("provider").is_some()
            {
                self.0.lock().unwrap().push(*metadata.level());
            }
        }
    }

    fn capture_managed_provider_events(
        events: &Arc<StdMutex<Vec<tracing::Level>>>,
    ) -> (tracing::subscriber::DefaultGuard, tracing::Dispatch) {
        // Other tests can register the same callsites without a subscriber.
        let keep_multi = tracing::Dispatch::new(tracing_subscriber::registry());
        let layer = ManagedProviderEvents(events.clone());
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
        tracing::callsite::rebuild_interest_cache();
        (guard, keep_multi)
    }

    #[async_trait::async_trait]
    impl CronJobExecutor for BlockingTestExecutor {
        async fn run_job(&self, job: &CronJob, _run_id: &str) -> Result<AgentResult, CronError> {
            self.started.fetch_add(1, Ordering::SeqCst);
            self.started_signal.add_permits(1);
            self.record_prompt(&job.prompt);
            let permit = self
                .release
                .acquire()
                .await
                .map_err(|e| CronError::Scheduler(format!("test semaphore closed: {e}")))?;
            drop(permit);
            self.completed.fetch_add(1, Ordering::SeqCst);
            if self.fail_delivery {
                return Err(CronError::Delivery("fixture delivery failed".into()));
            }
            Ok(AgentResult {
                messages: vec![Message::assistant(format!("finished {}", job.id))],
                finished_naturally: true,
                total_turns: 1,
                ..AgentResult::default()
            })
        }

        async fn deliver_error(
            &self,
            _job: &CronJob,
            _run_id: &str,
            _error_text: &str,
            _deliver: &crate::job::DeliverConfig,
            _owner: &crate::owner::CronJobOwner,
        ) -> Result<(), CronError> {
            Ok(())
        }
    }

    fn make_executor_scheduler(
        executor: Arc<BlockingTestExecutor>,
    ) -> (CronScheduler, tempfile::TempDir) {
        let dir = tempdir().expect("tempdir");
        let persistence = Arc::new(FileJobPersistence::with_dir(dir.path().to_path_buf()));
        (CronScheduler::new_with_executor(persistence, executor), dir)
    }

    fn make_executor_scheduler_with_provider(
        executor: Arc<BlockingTestExecutor>,
        provider: Arc<RecordingManagedProvider>,
    ) -> (CronScheduler, tempfile::TempDir) {
        let dir = tempdir().expect("tempdir");
        let persistence = Arc::new(FileJobPersistence::with_dir(dir.path().to_path_buf()));
        (
            CronScheduler::new_with_executor_and_managed_provider(
                persistence,
                executor,
                Some(provider),
            ),
            dir,
        )
    }

    fn due_test_job(prompt: &str) -> CronJob {
        let mut job = CronJob::new("*/5 * * * * *", prompt);
        job.next_run = Some(Timestamp::now() - SignedDuration::from_secs(5));
        job
    }

    async fn wait_for_count(counter: &AtomicUsize, expected: usize) {
        tokio::time::timeout(StdDuration::from_secs(2), async {
            loop {
                if counter.load(Ordering::SeqCst) >= expected {
                    return;
                }
                sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .expect("counter reached expected value");
    }

    #[tokio::test]
    async fn test_create_job_validates() {
        let mut job = CronJob::new("", "");
        job.prompt = "".to_string();
        // Validation should fail for empty schedule
        assert!(job.validate().is_err());
    }

    #[tokio::test]
    async fn test_job_status_active_by_default() {
        let job = CronJob::new("* * * * *", "test");
        assert_eq!(job.status, JobStatus::Active);
    }

    #[tokio::test]
    async fn test_scheduler_create_job_roundtrip() {
        let executor = Arc::new(BlockingTestExecutor::default());
        let (sched, dir) = make_executor_scheduler(executor.clone());
        let mut job = CronJob::new("0 * * * *", "hello");
        job.next_run = None;
        let id = sched.create_job(job).await.expect("create");
        let saved = sched.get_job(&id).await.expect("get");
        assert_eq!(saved.prompt, "hello");
        assert!(saved.next_run.is_some());

        let persistence = Arc::new(FileJobPersistence::with_dir(dir.path().to_path_buf()));
        let restored = CronScheduler::new_with_executor(persistence, executor);
        restored
            .load_persisted_jobs()
            .await
            .expect("load saved jobs");
        assert_eq!(restored.list_jobs().await, [saved]);
    }

    #[tokio::test]
    async fn scheduler_reports_unavailable_storage_without_registering_a_job() {
        let dir = tempdir().expect("temporary profile");
        let path = dir.path().join("jobs");
        std::fs::write(&path, "This path is a file.").unwrap();
        let persistence = Arc::new(FileJobPersistence::with_dir(path));
        let executor = Arc::new(BlockingTestExecutor::default());
        let scheduler = CronScheduler::new_with_executor(persistence, executor);

        assert!(matches!(
            scheduler.load_persisted_jobs().await,
            Err(CronError::Persistence(_))
        ));
        let job = CronJob::new("0 * * * *", "Summarise field notes");
        assert!(matches!(
            scheduler.create_job(job).await,
            Err(CronError::Persistence(_))
        ));
        assert!(scheduler.list_jobs().await.is_empty());
    }

    #[tokio::test]
    async fn test_scheduler_create_job_normalizes_workdir() {
        let sched = make_test_scheduler();
        let dir = tempdir().expect("workdir");
        let mut job = CronJob::new("0 * * * *", "hello");
        job.workdir = Some(dir.path().to_string_lossy().to_string());

        let id = sched.create_job(job).await.expect("create");
        let loaded = sched.get_job(&id).await.expect("get");
        assert_eq!(
            loaded.workdir,
            Some(
                std::fs::canonicalize(dir.path())
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            )
        );
    }

    #[tokio::test]
    async fn test_scheduler_rejects_invalid_workdir() {
        let sched = make_test_scheduler();
        let mut job = CronJob::new("0 * * * *", "hello");
        job.workdir = Some("relative/path".to_string());

        let err = sched.create_job(job).await.expect_err("invalid workdir");
        assert!(err.to_string().contains("absolute path"));
    }

    #[tokio::test]
    async fn job_lifecycle_validates_transitions_and_persists_the_schedule() {
        let executor = Arc::new(BlockingTestExecutor::default());
        executor.release.add_permits(1);
        let (scheduler, _dir) = make_executor_scheduler(executor.clone());
        let mut job = CronJob::new("0 9 * * *", "Summarise the fixture");
        assert!(matches!(
            scheduler.update_job("missing", job.clone()).await,
            Err(CronError::JobNotFound(id)) if id == "missing"
        ));
        job.id.clear();
        let id = scheduler.create_job(job).await.unwrap();
        assert!(!id.is_empty());
        let created = scheduler.get_job(&id).await.unwrap();
        assert!(created.next_run.is_some());
        assert!(matches!(
            scheduler.create_job(created.clone()).await,
            Err(CronError::JobAlreadyExists(existing)) if existing == id
        ));
        assert!(scheduler.resume_job(&id).await.is_err());

        scheduler.pause_job(&id).await.unwrap();
        assert!(matches!(
            scheduler.pause_job(&id).await,
            Err(CronError::JobPaused(paused)) if paused == id
        ));
        assert!(!scheduler.fire_managed_job(&id, None).await.unwrap());
        assert_eq!(
            scheduler.persistence.load_jobs().await.unwrap()[0].status,
            JobStatus::Paused
        );

        scheduler.resume_job(&id).await.unwrap();
        let mut revised = scheduler.get_job(&id).await.unwrap();
        assert_eq!(revised.status, JobStatus::Active);
        assert!(revised.next_run.is_some());
        revised.schedule = "0 12 * * *".into();
        revised.next_run = None;
        scheduler.update_job(&id, revised).await.unwrap();
        let mut scheduled = scheduler.get_job(&id).await.unwrap();
        assert_eq!(scheduled.schedule, "0 12 * * *");
        assert!(scheduled.next_run.is_some());
        assert_ne!(scheduled.next_run, created.next_run);
        assert_eq!(
            scheduler.persistence.load_jobs().await.unwrap(),
            [scheduled.clone()]
        );

        scheduled.status = JobStatus::Completed;
        scheduled.next_run = None;
        scheduler.update_job(&id, scheduled).await.unwrap();
        assert!(matches!(
            scheduler.pause_job(&id).await,
            Err(CronError::JobCompleted(completed)) if completed == id
        ));
        assert!(matches!(
            scheduler.run_job(&id).await,
            Err(CronError::JobCompleted(completed)) if completed == id
        ));
        assert_eq!(executor.started.load(Ordering::SeqCst), 0);
        scheduler.remove_job(&id).await.unwrap();
        assert!(scheduler.get_job(&id).await.is_none());
        assert!(scheduler.persistence.load_jobs().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn tick_due_jobs_dispatches_without_waiting_for_completion() {
        let executor = Arc::new(BlockingTestExecutor::default());
        let (sched, _dir) = make_executor_scheduler(executor.clone());
        let id = sched
            .create_job(due_test_job("slow"))
            .await
            .expect("create due job");

        let dispatched = sched.tick_due_jobs().await;
        assert_eq!(dispatched, 1);
        wait_for_count(&executor.started, 1).await;
        assert_eq!(executor.completed.load(Ordering::SeqCst), 0);

        executor.release.add_permits(1);
        wait_for_count(&executor.completed, 1).await;
        let completed = sched.get_job(&id).await.expect("job");
        assert_eq!(completed.run_count, 1);
        assert!(completed
            .last_output
            .as_deref()
            .is_some_and(|out| out.contains("finished")));
    }

    #[tokio::test]
    async fn finishing_a_running_job_does_not_restore_it_after_removal() {
        let executor = Arc::new(BlockingTestExecutor::default());
        let (sched, _dir) = make_executor_scheduler(executor.clone());
        let id = sched
            .create_job(due_test_job("remove during execution"))
            .await
            .expect("create due job");

        assert_eq!(sched.tick_due_jobs().await, 1);
        wait_for_count(&executor.started, 1).await;
        sched.remove_job(&id).await.expect("remove the running job");
        executor.release.add_permits(1);
        tokio::time::timeout(StdDuration::from_secs(2), async {
            while sched.running_job_ids.lock().unwrap().contains(&id) {
                sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .expect("the running job finished");

        assert!(sched.get_job(&id).await.is_none());
        assert!(sched
            .persistence
            .load_jobs()
            .await
            .expect("read persistence")
            .iter()
            .all(|job| job.id != id));
    }

    #[tokio::test]
    async fn finishing_a_running_job_preserves_concurrent_pause_and_edits() {
        let executor = Arc::new(BlockingTestExecutor::default());
        let (sched, dir) = make_executor_scheduler(executor.clone());
        let id = sched
            .create_job(due_test_job("original prompt"))
            .await
            .expect("create due job");

        assert_eq!(sched.tick_due_jobs().await, 1);
        tokio::time::timeout(StdDuration::from_secs(2), executor.started_signal.acquire())
            .await
            .expect("scheduled run started")
            .expect("started semaphore open")
            .forget();

        let mut edited = sched.get_job(&id).await.expect("job exists");
        edited.prompt = "updated while running".to_string();
        edited.name = Some("renamed while running".to_string());
        sched
            .update_job(&id, edited)
            .await
            .expect("update running job");
        sched.pause_job(&id).await.expect("pause running job");

        executor.release.add_permits(1);
        tokio::time::timeout(StdDuration::from_secs(2), async {
            while sched.running_job_ids.lock().unwrap().contains(&id) {
                sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .expect("finish_scheduled_job completed");

        let stored = sched.get_job(&id).await.expect("job still exists");
        assert_eq!(stored.status, JobStatus::Paused);
        assert_eq!(stored.prompt, "updated while running");
        assert_eq!(stored.name.as_deref(), Some("renamed while running"));
        assert_eq!(stored.run_count, 1);
        assert!(stored.last_run.is_some());
        assert_eq!(stored.last_output, Some(format!("finished {id}")));
        let persisted = FileJobPersistence::with_dir(dir.path().to_path_buf())
            .load_jobs()
            .await
            .expect("load persisted jobs");
        assert_eq!(persisted, [stored]);

        let fail_executor = Arc::new(BlockingTestExecutor::default());
        let (fail_sched, fail_dir) = make_executor_scheduler(fail_executor.clone());
        let fail_id = fail_sched
            .create_job(due_test_job("fail while paused"))
            .await
            .expect("create due job");

        assert_eq!(fail_sched.tick_due_jobs().await, 1);
        tokio::time::timeout(
            StdDuration::from_secs(2),
            fail_executor.started_signal.acquire(),
        )
        .await
        .expect("failing run started")
        .expect("started semaphore open")
        .forget();
        fail_sched
            .pause_job(&fail_id)
            .await
            .expect("pause failing job");

        fail_executor.release.close();
        tokio::time::timeout(StdDuration::from_secs(2), async {
            while fail_sched
                .running_job_ids
                .lock()
                .unwrap()
                .contains(&fail_id)
            {
                sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .expect("failed finish_scheduled_job completed");

        let paused_after_fail = fail_sched
            .get_job(&fail_id)
            .await
            .expect("job still exists");
        assert_eq!(paused_after_fail.status, JobStatus::Paused);
        let persisted_failed = FileJobPersistence::with_dir(fail_dir.path().to_path_buf())
            .load_jobs()
            .await
            .expect("load persisted jobs");
        assert_eq!(persisted_failed, [paused_after_fail]);
    }

    #[tokio::test]
    async fn tick_due_jobs_skips_duplicate_while_job_is_running() {
        let executor = Arc::new(BlockingTestExecutor::default());
        let (sched, _dir) = make_executor_scheduler(executor.clone());
        let id = sched
            .create_job(due_test_job("dedupe"))
            .await
            .expect("create due job");

        assert_eq!(sched.tick_due_jobs().await, 1);
        wait_for_count(&executor.started, 1).await;

        assert_eq!(sched.tick_due_jobs().await, 0);
        let duplicate = tokio::time::timeout(StdDuration::from_secs(2), sched.run_job(&id))
            .await
            .expect("a duplicate manual trigger must return before the running job finishes");
        assert!(matches!(
            duplicate,
            Err(CronError::Scheduler(message)) if message.contains("already running")
        ));
        assert_eq!(executor.started.load(Ordering::SeqCst), 1);

        executor.release.add_permits(1);
        wait_for_count(&executor.completed, 1).await;
    }

    #[tokio::test]
    async fn tick_due_jobs_serializes_workdir_jobs_without_blocking_dispatch() {
        let executor = Arc::new(BlockingTestExecutor::default());
        let (sched, _dir) = make_executor_scheduler(executor.clone());
        let workdir = tempdir().expect("workdir");
        for prompt in ["first", "second"] {
            let mut job = due_test_job(prompt);
            job.workdir = Some(workdir.path().to_string_lossy().to_string());
            sched.create_job(job).await.expect("create due workdir job");
        }

        let dispatched = sched.tick_due_jobs().await;
        assert_eq!(dispatched, 2);
        wait_for_count(&executor.started, 1).await;
        sleep(StdDuration::from_millis(50)).await;
        assert_eq!(
            executor.started.load(Ordering::SeqCst),
            1,
            "second workdir job must wait for the sequential run lock"
        );

        executor.release.add_permits(1);
        wait_for_count(&executor.started, 2).await;
        executor.release.add_permits(1);
        wait_for_count(&executor.completed, 2).await;
    }

    #[tokio::test]
    async fn tick_due_jobs_injects_context_without_persisting_augmented_prompt() {
        let executor = Arc::new(BlockingTestExecutor::default());
        let (sched, _dir) = make_executor_scheduler(executor.clone());
        let mut source = CronJob::new("0 * * * *", "collect");
        source.last_output = Some("latest source output".to_string());
        let source_id = source.id.clone();
        sched.create_job(source).await.expect("create source job");

        let mut target = due_test_job("summarize");
        target.context_from = Some(vec![source_id]);
        let target_id = sched.create_job(target).await.expect("create target job");

        assert_eq!(sched.tick_due_jobs().await, 1);
        wait_for_count(&executor.started, 1).await;
        executor.release.add_permits(1);
        wait_for_count(&executor.completed, 1).await;

        let prompts = executor.recorded_prompts();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("latest source output"));

        let stored = sched.get_job(&target_id).await.expect("stored target");
        assert_eq!(stored.prompt, "summarize");
        assert!(!stored.prompt.contains("latest source output"));
    }

    #[tokio::test]
    async fn backend_lists_and_manually_runs_a_paused_job_then_removes_it() {
        use crate::backend::ScheduledCronjobBackend;
        use hermes_tools::CronjobBackend;
        use serde_json::{json, Value};

        let executor = Arc::new(BlockingTestExecutor::default());
        executor.release.add_permits(1);
        let provider = Arc::new(RecordingManagedProvider::default());
        let (scheduler, dir) = make_executor_scheduler_with_provider(executor.clone(), provider);
        let scheduler = Arc::new(scheduler);
        let backend = ScheduledCronjobBackend::new(scheduler.clone());
        let id = scheduler
            .create_job(CronJob::new("0 * * * *", "Summarise the sample report"))
            .await
            .unwrap();

        let paused: Value = serde_json::from_str(&backend.pause(&id).await.unwrap()).unwrap();
        assert_eq!(paused, json!({"action": "paused", "id": id}));
        let listing: Value = serde_json::from_str(&backend.list().await.unwrap()).unwrap();
        assert_eq!(listing["count"], 1);
        assert_eq!(listing["jobs"][0]["id"], id);
        assert_eq!(listing["jobs"][0]["status"], "paused");

        let ran = tokio::time::timeout(StdDuration::from_secs(5), backend.run(&id))
            .await
            .expect("manual run completed")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&ran).unwrap(),
            json!({
                "action": "ran", "id": id,
                "finished_naturally": true, "turns": 1,
                "output": format!("finished {id}"),
            })
        );
        assert_eq!(executor.recorded_prompts(), ["Summarise the sample report"]);
        let persisted = FileJobPersistence::with_dir(dir.path().to_path_buf());
        let jobs = persisted.load_jobs().await.unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status, JobStatus::Paused);
        assert_eq!(jobs[0].run_count, 0);
        assert!(jobs[0].last_run.is_some());
        assert_eq!(jobs[0].last_output, Some(format!("finished {id}")));

        let resumed: Value = serde_json::from_str(&backend.resume(&id).await.unwrap()).unwrap();
        assert_eq!(resumed, json!({"action": "resumed", "id": id}));
        assert_eq!(
            scheduler.get_job(&id).await.unwrap().status,
            JobStatus::Active
        );
        let removed: Value = serde_json::from_str(&backend.remove(&id).await.unwrap()).unwrap();
        assert_eq!(removed, json!({"action": "removed", "id": id}));
        assert!(scheduler.get_job(&id).await.is_none());
        assert!(persisted.load_jobs().await.unwrap().is_empty());
        assert!(matches!(
            backend.remove(&id).await,
            Err(hermes_core::ToolError::ExecutionFailed(message))
                if message == format!("cron job not found: {id}")
        ));
    }

    #[tokio::test]
    async fn managed_provider_reconciles_mutations_and_cancels_disabled_jobs() {
        let events = Arc::new(StdMutex::new(Vec::new()));
        let _capture = capture_managed_provider_events(&events);
        let executor = Arc::new(BlockingTestExecutor::default());
        let provider = Arc::new(RecordingManagedProvider::default());
        let (sched, _dir) = make_executor_scheduler_with_provider(executor, provider.clone());

        let id = sched
            .create_job(CronJob::new("0 * * * *", "managed"))
            .await
            .expect("create managed job");
        assert_eq!(provider.reconcile_count(), 1);
        assert!(events.lock().unwrap().contains(&tracing::Level::INFO));

        sched.pause_job(&id).await.expect("pause");
        assert_eq!(provider.cancels(), vec![id.clone()]);

        sched.resume_job(&id).await.expect("resume");
        assert_eq!(provider.reconcile_count(), 2);

        sched.remove_job(&id).await.expect("remove");
        assert_eq!(provider.cancels(), vec![id.clone(), id]);
    }

    #[tokio::test]
    async fn managed_fire_dispatches_once_and_ignores_stale_fire_at() {
        let executor = Arc::new(BlockingTestExecutor::default());
        let provider = Arc::new(RecordingManagedProvider::default());
        let (sched, _dir) = make_executor_scheduler_with_provider(executor.clone(), provider);
        let fire_at = Timestamp::now() + SignedDuration::from_secs(30);
        let mut job = CronJob::new("*/5 * * * * *", "managed fire");
        job.next_run = Some(fire_at);
        let id = sched.create_job(job).await.expect("create");

        let stale = sched
            .fire_managed_job(&id, Some(fire_at + SignedDuration::from_secs(1)))
            .await
            .expect("stale fire");
        assert!(!stale);
        assert_eq!(executor.started.load(Ordering::SeqCst), 0);

        let accepted = sched
            .fire_managed_job(&id, Some(fire_at))
            .await
            .expect("accepted fire");
        assert!(accepted);
        wait_for_count(&executor.started, 1).await;

        let duplicate = sched
            .fire_managed_job(&id, Some(fire_at))
            .await
            .expect("duplicate fire");
        assert!(!duplicate);
        assert_eq!(executor.started.load(Ordering::SeqCst), 1);

        executor.release.add_permits(1);
        wait_for_count(&executor.completed, 1).await;
        let stored = sched.get_job(&id).await.expect("stored");
        assert_ne!(stored.next_run, Some(fire_at));
        assert_eq!(stored.run_count, 1);
    }

    #[tokio::test]
    async fn manual_and_managed_runs_use_context_without_changing_the_saved_prompt() {
        for reject_requests in [false, true] {
            let executor = Arc::new(BlockingTestExecutor::default());
            executor.release.add_permits(1);
            let provider = Arc::new(RecordingManagedProvider {
                reject_requests,
                ..RecordingManagedProvider::default()
            });
            let (scheduler, dir) =
                make_executor_scheduler_with_provider(executor.clone(), provider.clone());
            let mut source = CronJob::new("0 * * * *", "Collect the digest");
            source.last_output = Some("Field notes are ready".into());
            let source_id = scheduler.create_job(source).await.unwrap();
            let mut target = CronJob::new("0 * * * *", "Summarise the digest");
            target.context_from = Some(vec![source_id]);
            let target_id = scheduler.create_job(target).await.unwrap();
            let created = scheduler.get_job(&target_id).await.unwrap();
            assert_eq!(created.prompt, "Summarise the digest");
            assert_eq!(provider.reconcile_count(), 2);

            scheduler.start().await;
            assert_eq!(provider.reconcile_count(), 3);
            scheduler.start().await;
            assert!(scheduler.is_running().await);
            assert_eq!(provider.reconcile_count(), 3);

            scheduler.run_job(&target_id).await.expect("manual run");
            let manual = scheduler.get_job(&target_id).await.unwrap();
            assert_eq!(manual.prompt, created.prompt);
            assert_eq!(manual.run_count, 0);
            assert_eq!(manual.next_run, created.next_run);
            assert_eq!(provider.reconcile_count(), 3);

            assert!(scheduler.fire_managed_job(&target_id, None).await.unwrap());
            tokio::time::timeout(StdDuration::from_secs(5), async {
                while scheduler
                    .running_job_ids
                    .lock()
                    .unwrap()
                    .contains(&target_id)
                {
                    sleep(StdDuration::from_millis(10)).await;
                }
            })
            .await
            .expect("managed run finished");
            scheduler.stop().await;
            assert!(!scheduler.is_running().await);
            assert_eq!(provider.reconcile_count(), 4);

            let prompts = executor.recorded_prompts();
            assert_eq!(prompts.len(), 2);
            assert_eq!(prompts[0], prompts[1]);
            assert!(prompts[0].contains("Field notes are ready"));
            assert!(prompts[0].ends_with("Summarise the digest"));
            let stored = scheduler.get_job(&target_id).await.unwrap();
            assert_eq!(stored.prompt, created.prompt);
            assert_eq!(stored.run_count, 1);
            assert_eq!(stored.status, JobStatus::Active);
            assert!(stored.next_run.unwrap() > manual.next_run.unwrap());
            let persistence = FileJobPersistence::with_dir(dir.path().to_path_buf());
            assert!(persistence.load_jobs().await.unwrap().contains(&stored));
        }
    }

    #[tokio::test]
    async fn managed_provider_errors_keep_local_cron_mutations() {
        let events = Arc::new(StdMutex::new(Vec::new()));
        let _subscriber = capture_managed_provider_events(&events);
        let executor = Arc::new(BlockingTestExecutor::default());
        let (mut sched, dir) = make_executor_scheduler(executor);
        let provider = Arc::new(RecordingManagedProvider {
            reject_requests: true,
            ..RecordingManagedProvider::default()
        });
        sched.set_managed_provider(provider.clone());
        let persistence = FileJobPersistence::with_dir(dir.path().to_path_buf());

        let id = sched
            .create_job(CronJob::new("0 * * * *", "collect local digest"))
            .await
            .expect("local creation and persistence should succeed");
        assert_eq!(provider.reconcile_count(), 1);
        assert!(matches!(persistence.load_jobs().await.unwrap().as_slice(), [job] if job.id == id));

        sched
            .remove_job(&id)
            .await
            .expect("local removal should succeed");
        assert_eq!(provider.cancels(), vec![id.clone()]);
        assert!(sched.get_job(&id).await.is_none());
        assert!(persistence.load_jobs().await.unwrap().is_empty());
        assert_eq!(events.lock().unwrap().as_slice(), [tracing::Level::WARN; 2]);
    }

    #[tokio::test]
    async fn managed_scheduler_start_reconciles_once_until_stopped() {
        for reject_requests in [false, true] {
            let provider = Arc::new(RecordingManagedProvider {
                reject_requests,
                ..RecordingManagedProvider::default()
            });
            let executor = Arc::new(BlockingTestExecutor::default());
            let (scheduler, _dir) =
                make_executor_scheduler_with_provider(executor, provider.clone());
            let events = Arc::new(StdMutex::new(Vec::new()));
            let _subscriber = capture_managed_provider_events(&events);

            scheduler.start().await;
            scheduler.start().await;
            assert!(scheduler.is_running().await);
            assert_eq!(provider.reconcile_count(), 1);

            scheduler.stop().await;
            assert!(!scheduler.is_running().await);
            scheduler.start().await;
            assert_eq!(provider.reconcile_count(), 2);
            scheduler.stop().await;
            let expected_level = if reject_requests {
                tracing::Level::WARN
            } else {
                tracing::Level::INFO
            };
            assert_eq!(events.lock().unwrap().as_slice(), [expected_level; 2]);
        }
    }

    #[tokio::test]
    async fn managed_rearm_failure_keeps_the_completed_run_in_storage() {
        let provider = Arc::new(RecordingManagedProvider {
            reject_requests: true,
            ..RecordingManagedProvider::default()
        });
        let executor = Arc::new(BlockingTestExecutor::default());
        executor.release.add_permits(1);
        let (scheduler, dir) = make_executor_scheduler_with_provider(executor, provider.clone());
        let id = scheduler
            .create_job(due_test_job("summarise the agenda"))
            .await
            .unwrap();
        let events = Arc::new(StdMutex::new(Vec::new()));
        let _subscriber = capture_managed_provider_events(&events);

        assert!(scheduler.fire_managed_job(&id, None).await.unwrap());
        tokio::time::timeout(StdDuration::from_secs(2), async {
            while scheduler.running_job_ids.lock().unwrap().contains(&id) {
                sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .expect("managed dispatch finished");

        assert_eq!(provider.reconcile_count(), 2);
        let completed = scheduler.get_job(&id).await.unwrap();
        assert_eq!(completed.run_count, 1);
        assert!(completed.last_run.is_some());
        let persisted = FileJobPersistence::with_dir(dir.path().to_path_buf());
        assert_eq!(persisted.load_jobs().await.unwrap(), [completed]);
        assert_eq!(events.lock().unwrap().as_slice(), [tracing::Level::WARN]);
    }

    #[tokio::test]
    async fn manual_run_requires_current_storage_and_can_be_retried() {
        let dir = tempdir().unwrap();
        let jobs = dir.path().join("jobs");
        let backup = dir.path().join("saved-jobs");
        let persistence = Arc::new(FileJobPersistence::with_dir(jobs.clone()));
        let executor = Arc::new(BlockingTestExecutor::default());
        let scheduler = CronScheduler::new_with_executor(persistence.clone(), executor.clone());
        let id = scheduler
            .create_job(due_test_job("summarise the workshop"))
            .await
            .unwrap();
        let original = scheduler.get_job(&id).await.unwrap();

        std::fs::rename(&jobs, &backup).unwrap();
        std::fs::write(&jobs, "The job directory is unavailable.").unwrap();
        executor.release.add_permits(1);
        assert!(matches!(
            scheduler.run_job(&id).await,
            Err(CronError::Persistence(_))
        ));
        assert_eq!(executor.completed.load(Ordering::SeqCst), 0);

        std::fs::remove_file(&jobs).unwrap();
        std::fs::rename(&backup, &jobs).unwrap();
        assert_eq!(persistence.load_jobs().await.unwrap(), [original]);
        scheduler.run_job(&id).await.unwrap();
        assert_eq!(executor.completed.load(Ordering::SeqCst), 1);

        let completed = scheduler.get_job(&id).await.unwrap();
        assert!(completed.last_run.is_some());
        assert_eq!(completed.run_count, 0);
        assert_eq!(persistence.load_jobs().await.unwrap(), [completed]);
    }

    #[test]
    fn cron_context_clips_unicode_and_skips_unavailable_digests() {
        let digest = "é".repeat(MAX_CONTEXT_CHARS);
        let source = CronJob {
            last_output: Some(format!("  {digest}excess  ")),
            ..CronJob::new("0 * * * *", "collect")
        };
        let blank = CronJob {
            last_output: Some("   ".into()),
            ..CronJob::new("0 * * * *", "collect other digest")
        };
        let target = CronJob {
            context_from: Some(vec![
                "missing-digest".into(),
                blank.id.clone(),
                source.id.clone(),
            ]),
            ..CronJob::new("0 * * * *", "summarize")
        };
        let source_id = source.id.clone();
        let jobs = HashMap::from([(source.id.clone(), source), (blank.id.clone(), blank)]);

        let context = build_context_prefix_for_job(&target, &jobs).expect("one digest");
        assert!(context.starts_with(&format!("## Output from job '{source_id}'")));
        assert_eq!(context.matches("## Output").count(), 1);
        let clipped = format!("```\n{digest}…\n\n[... output truncated ...]\n```");
        assert!(context.ends_with(&clipped));
    }

    #[test]
    fn latest_cron_output_uses_the_last_nonblank_assistant_reply() {
        let result = AgentResult {
            messages: vec![
                Message::assistant("first draft"),
                Message::assistant("  final digest \n"),
                Message::assistant_with_tool_calls(None, vec![]),
                Message::assistant(" \t "),
                Message::user("thanks"),
            ],
            ..AgentResult::default()
        };
        assert_eq!(
            latest_assistant_output(&result).as_deref(),
            Some("final digest")
        );
        assert_eq!(latest_assistant_output(&AgentResult::default()), None);
    }

    #[test]
    fn test_build_context_prefix_injects_recent_output() {
        let source = CronJob {
            last_output: Some("Latest digest".to_string()),
            ..CronJob::new("0 * * * *", "collect")
        };
        let target = CronJob {
            context_from: Some(vec![source.id.clone()]),
            ..CronJob::new("0 * * * *", "summarize")
        };
        let mut jobs = HashMap::new();
        jobs.insert(source.id.clone(), source.clone());
        jobs.insert(target.id.clone(), target.clone());

        let prefix = build_context_prefix_for_job(&target, &jobs).expect("prefix");
        assert!(prefix.contains("Output from job"));
        assert!(prefix.contains("Latest digest"));
    }

    #[test]
    fn test_build_context_prefix_silent_when_no_output() {
        let source = CronJob::new("0 * * * *", "collect");
        let target = CronJob {
            context_from: Some(vec![source.id.clone()]),
            ..CronJob::new("0 * * * *", "summarize")
        };
        let mut jobs = HashMap::new();
        jobs.insert(source.id.clone(), source.clone());
        jobs.insert(target.id.clone(), target.clone());

        assert!(build_context_prefix_for_job(&target, &jobs).is_none());
    }

    #[test]
    fn test_build_context_prefix_skips_invalid_job_ids() {
        let target = CronJob {
            context_from: Some(vec!["../../../etc/passwd".to_string()]),
            ..CronJob::new("0 * * * *", "summarize")
        };
        let jobs = HashMap::new();
        assert!(build_context_prefix_for_job(&target, &jobs).is_none());
    }

    struct ToggleFailSavePersistence {
        inner: FileJobPersistence,
        coordinated: bool,
        fail_save: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl JobPersistence for ToggleFailSavePersistence {
        fn coordination_dir(&self) -> Option<std::path::PathBuf> {
            if self.coordinated {
                self.inner.coordination_dir()
            } else {
                None
            }
        }

        async fn save_jobs(
            &self,
            jobs: &[CronJob],
        ) -> Result<(), crate::persistence::CronPersistenceError> {
            self.inner.save_jobs(jobs).await
        }

        async fn load_jobs(
            &self,
        ) -> Result<Vec<CronJob>, crate::persistence::CronPersistenceError> {
            self.inner.load_jobs().await
        }

        async fn save_job(
            &self,
            job: &CronJob,
        ) -> Result<(), crate::persistence::CronPersistenceError> {
            if self.fail_save.load(Ordering::SeqCst) {
                return Err(crate::persistence::CronPersistenceError::Corrupted(
                    "injected save failure".into(),
                ));
            }
            self.inner.save_job(job).await
        }

        async fn delete_job(
            &self,
            id: &str,
        ) -> Result<(), crate::persistence::CronPersistenceError> {
            self.inner.delete_job(id).await
        }
    }

    #[tokio::test]
    async fn cron_runner_executor_deliver_error_and_closed_executor_cover_error_paths() {
        let runner = CronRunner::new(
            Arc::new(crate::runner::tests::MockLlmProvider::Success),
            Arc::new(hermes_agent::agent_loop::ToolRegistry::new()),
        );
        let owner = crate::owner::CronJobOwner::local_cli(vec!["read_file".into()]);
        let delivery = crate::job::DeliverConfig {
            target: crate::job::DeliverTarget::Local,
            platform: None,
        };
        let direct_job = CronJob::new("* * * * *", "direct error").with_owner(owner.clone());
        CronJobExecutor::deliver_error(&runner, &direct_job, "run-1", "boom", &delivery, &owner)
            .await
            .expect("deliver error");

        let executor = Arc::new(BlockingTestExecutor::default());
        executor.release.close();
        let (mut sched, _dir) = make_executor_scheduler(executor);
        let (tx, rx) = broadcast::channel(4);
        drop(rx);
        sched.set_completion_broadcast(tx);

        let mut job = due_test_job("closed executor job").with_owner(owner);
        job.deliver = Some(delivery);
        let id = sched.create_job(job).await.unwrap();

        let err = sched.run_job(&id).await.expect_err("closed semaphore");
        assert!(err.to_string().contains("test semaphore closed"), "{err}");

        let dispatched = sched.tick_due_jobs().await;
        assert_eq!(dispatched, 1);
        tokio::time::timeout(StdDuration::from_secs(2), async {
            while sched.running_job_ids.lock().unwrap().contains(&id) {
                sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .expect("scheduled failure cleared");
    }

    #[tokio::test]
    async fn start_then_immediate_stop_and_persistence_or_removal_edges() {
        let dir = tempdir().unwrap();
        let persistence = Arc::new(ToggleFailSavePersistence {
            inner: FileJobPersistence::with_dir(dir.path().to_path_buf()),
            coordinated: false,
            fail_save: std::sync::atomic::AtomicBool::new(false),
        });
        persistence.save_jobs(&[]).await.unwrap();
        assert!(persistence.load_jobs().await.unwrap().is_empty());
        persistence.delete_job("missing").await.unwrap();

        let executor = Arc::new(BlockingTestExecutor::default());
        executor.release.add_permits(1);
        let sched = CronScheduler::new_with_executor(persistence.clone(), executor);

        sched.start().await;
        sched.stop().await;
        tokio::task::yield_now().await;
        assert!(!sched.is_running().await);

        let id = sched
            .create_job(due_test_job("persist failure"))
            .await
            .unwrap();
        persistence.fail_save.store(true, Ordering::SeqCst);
        assert_eq!(sched.tick_due_jobs().await, 1);
        tokio::time::timeout(StdDuration::from_secs(2), async {
            while sched.running_job_ids.lock().unwrap().contains(&id) {
                sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .expect("scheduled run completed despite save error");
        assert!(matches!(
            sched.pause_job(&id).await,
            Err(CronError::Persistence(_))
        ));
        assert_eq!(sched.get_job(&id).await.unwrap().status, JobStatus::Active);
        persistence.fail_save.store(false, Ordering::SeqCst);
        sched.pause_job(&id).await.unwrap();
        persistence.fail_save.store(true, Ordering::SeqCst);
        assert!(matches!(
            sched.resume_job(&id).await,
            Err(CronError::Persistence(_))
        ));
        assert_eq!(sched.get_job(&id).await.unwrap().status, JobStatus::Paused);
        persistence.fail_save.store(false, Ordering::SeqCst);
        sched.resume_job(&id).await.unwrap();

        let executor2 = Arc::new(BlockingTestExecutor::default());
        let (sched2, _dir2) = make_executor_scheduler(executor2.clone());
        let sched2 = Arc::new(sched2);
        let id2 = sched2
            .create_job(due_test_job("removed while running"))
            .await
            .unwrap();
        let run_handle = {
            let sched2 = sched2.clone();
            let id2 = id2.clone();
            tokio::spawn(async move { sched2.run_job(&id2).await })
        };
        tokio::time::timeout(StdDuration::from_secs(2), async {
            while executor2.started.load(Ordering::SeqCst) == 0 {
                sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await
        .expect("manual run started");
        sched2.remove_job(&id2).await.unwrap();
        executor2.release.add_permits(1);
        run_handle.await.unwrap().expect("manual run completes");
    }
}
