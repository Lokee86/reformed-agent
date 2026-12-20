//! Benchmark runner.
//!
//! Orchestrates execution of benchmark tasks with optional parallelism via
//! [`futures::stream::StreamExt::buffer_unordered`]. Per-task work is delegated
//! to a [`TaskRollout`]; verification uses the adapter's [`crate::verifier::Verifier`].

use std::sync::Arc;
use tokio::time::Instant;

use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::adapter::{BenchmarkAdapter, TaskSpec};
use crate::error::EvalError;
use crate::result::{AggregateMetrics, RunRecord, TaskResult, TaskStatus};
use crate::verifier::VerificationOutcome;

/// Configuration for a benchmark run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerConfig {
    /// Model identifier (e.g. `"anthropic/claude-sonnet-4"`).
    pub model: String,
    /// Maximum concurrent tasks. Defaults to the number of CPU cores.
    pub concurrency: u32,
    /// Optional cap on tasks (e.g. for smoke-test subsets).
    pub max_tasks: Option<u32>,
    /// Comma-separated tokens matched against task id or category (substring, case-insensitive).
    pub task_filter: Option<String>,
    /// Seed for any randomised subsampling.
    pub seed: u64,
    /// When false, return on the first observed failure and drop in-flight task futures.
    pub continue_on_error: bool,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            concurrency: num_cpus_fallback(),
            max_tasks: None,
            task_filter: None,
            seed: 0,
            continue_on_error: true,
        }
    }
}

/// Drives a single task: produce an agent final state blob for verification.
#[async_trait]
pub trait TaskRollout: Send + Sync {
    async fn execute(&self, task: &TaskSpec) -> Result<serde_json::Value, EvalError>;
}

/// Benchmark runner.
pub struct Runner {
    pub config: RunnerConfig,
}

impl Runner {
    pub fn new(config: RunnerConfig) -> Self {
        Self { config }
    }

    /// Run all (filtered) tasks: rollout → verify → optional post-process, then aggregate.
    ///
    /// `adapter` and `rollout` are wrapped in [`Arc`] to allow concurrent task execution.
    pub async fn run<A, R>(&self, adapter: Arc<A>, rollout: Arc<R>) -> Result<RunRecord, EvalError>
    where
        A: BenchmarkAdapter + Send + Sync + 'static,
        R: TaskRollout + Send + Sync + 'static,
    {
        let started_at = jiff::Timestamp::now();
        let run_id = Uuid::new_v4().to_string();
        let meta = adapter.metadata();

        let mut tasks = adapter.load_tasks().await?;
        apply_task_filters(
            &mut tasks,
            self.config.max_tasks,
            self.config.task_filter.as_deref(),
        );

        if tasks.is_empty() {
            return Err(EvalError::DatasetLoad(
                "no tasks after filter (empty dataset or filter too strict)".into(),
            ));
        }

        let concurrency = self.config.concurrency.max(1) as usize;
        let model = self.config.model.clone();
        let seed = self.config.seed;
        let continue_on_error = self.config.continue_on_error;

        let mut indexed_results = Vec::with_capacity(tasks.len());
        let mut pending = stream::iter(tasks.into_iter().enumerate())
            .map(|(idx, task)| {
                let adapter = adapter.clone();
                let rollout = rollout.clone();
                async move { (idx, run_one_task(adapter, rollout, task).await) }
            })
            .buffer_unordered(concurrency);

        while let Some((idx, result)) = pending.next().await {
            // Returning drops the other in-flight futures before admitting any more work.
            if !continue_on_error
                && matches!(
                    result.status,
                    TaskStatus::Error | TaskStatus::Failed | TaskStatus::Timeout
                )
            {
                return Err(EvalError::TaskExecution(format!(
                    "task {} status {:?}: {:?}",
                    result.task_id, result.status, result.error
                )));
            }
            indexed_results.push((idx, result));
        }
        indexed_results.sort_by_key(|(i, _)| *i);
        let task_results: Vec<TaskResult> = indexed_results.into_iter().map(|(_, tr)| tr).collect();

        let metrics = aggregate_metrics(&task_results)?;
        let finished_at = jiff::Timestamp::now();

        Ok(RunRecord {
            run_id,
            benchmark: meta,
            started_at,
            finished_at: Some(finished_at),
            seed,
            concurrency: self.config.concurrency,
            model,
            tasks: task_results,
            metrics,
        })
    }
}

async fn run_one_task<A, R>(adapter: Arc<A>, rollout: Arc<R>, task: TaskSpec) -> TaskResult
where
    A: BenchmarkAdapter + Send + Sync + ?Sized,
    R: TaskRollout + Send + Sync + ?Sized,
{
    let start = Instant::now();
    let mut phase = "rollout";
    let mut turns = None;
    let mut tokens = None;
    let mut cost = None;
    let mut verified = None;
    let execution = async {
        let state = rollout.execute(&task).await?;
        // Both compact and full AgentLoopRollout states use these fields.
        turns = state
            .get("total_turns")
            .and_then(|v| u32::try_from(v.as_u64()?).ok());
        if let Some(usage) = state.get("usage") {
            tokens = usage["prompt_tokens"]
                .as_u64()
                .zip(usage["completion_tokens"].as_u64());
            cost = usage["estimated_cost"].as_f64().filter(|n| *n >= 0.0);
        }
        phase = "verification";
        let outcome = adapter.verifier().verify(&task, &state).await?;
        verified = Some(outcome.clone());
        phase = "post-processing";
        adapter.post_process(&task, outcome).await
    };
    let (status, outcome, error) = match tokio::time::timeout(task.timeout, execution).await {
        Err(_) => (
            TaskStatus::Timeout,
            VerificationOutcome::fail(format!("{phase} timed out")),
            Some(format!("timeout after {:?}", task.timeout)),
        ),
        Ok(Err(err)) => (
            TaskStatus::Error,
            verified.unwrap_or_else(|| VerificationOutcome::fail(err.to_string())),
            Some(err.to_string()),
        ),
        Ok(Ok(outcome)) => (
            if outcome.passed {
                TaskStatus::Passed
            } else {
                TaskStatus::Failed
            },
            outcome,
            None,
        ),
    };
    let (tokens_input, tokens_output) = tokens.unwrap_or_default();
    TaskResult {
        task_id: task.task_id,
        category: task.category,
        status,
        outcome,
        agent_turns: turns.unwrap_or_default(),
        turns_reported: turns.is_some(),
        duration: start.elapsed(),
        tokens_input,
        tokens_output,
        tokens_reported: tokens.is_some(),
        cost_usd: cost.unwrap_or_default(),
        cost_reported: cost.is_some(),
        error,
    }
}

fn apply_task_filters(tasks: &mut Vec<TaskSpec>, max_tasks: Option<u32>, filter: Option<&str>) {
    if let Some(f) = filter {
        let tokens: Vec<String> = f
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !tokens.is_empty() {
            tasks.retain(|t| {
                tokens.iter().any(|tok| {
                    t.task_id.to_lowercase().contains(tok.as_str())
                        || t.category
                            .as_ref()
                            .map(|c| c.to_lowercase().contains(tok.as_str()))
                            .unwrap_or(false)
                })
            });
        }
    }
    if let Some(n) = max_tasks {
        tasks.truncate(n as usize);
    }
}

fn aggregate_metrics(tasks: &[TaskResult]) -> Result<AggregateMetrics, EvalError> {
    let total = tasks.len() as u32;
    let mut passed = 0u32;
    let mut failed = 0u32;
    let mut timeout = 0u32;
    let mut error = 0u32;
    let mut skipped = 0u32;
    let mut total_duration = std::time::Duration::ZERO;
    let mut total_tokens_in = 0u64;
    let mut total_tokens_out = 0u64;
    let mut total_cost = 0.0f64;

    for t in tasks {
        let overflow = |field| EvalError::TaskExecution(format!("aggregate {field} overflow"));
        total_duration = total_duration
            .checked_add(t.duration)
            .ok_or_else(|| overflow("duration"))?;
        total_tokens_in = total_tokens_in
            .checked_add(t.tokens_input)
            .ok_or_else(|| overflow("input tokens"))?;
        total_tokens_out = total_tokens_out
            .checked_add(t.tokens_output)
            .ok_or_else(|| overflow("output tokens"))?;
        total_cost += t.cost_usd;
        if !total_cost.is_finite() {
            return Err(overflow("cost"));
        }
        match t.status {
            TaskStatus::Passed => passed += 1,
            TaskStatus::Failed => failed += 1,
            TaskStatus::Timeout => timeout += 1,
            TaskStatus::Error => error += 1,
            TaskStatus::Skipped => skipped += 1,
        }
    }

    let pass_at_1 = if total > 0 {
        passed as f64 / total as f64
    } else {
        0.0
    };

    Ok(AggregateMetrics {
        total,
        passed,
        failed,
        timeout,
        error,
        skipped,
        pass_at_1,
        total_duration,
        total_tokens_input: total_tokens_in,
        total_tokens_output: total_tokens_out,
        total_cost_usd: total_cost,
        tasks_with_tokens: tasks.iter().filter(|t| t.tokens_reported).count() as u32,
        tasks_with_cost: tasks.iter().filter(|t| t.cost_reported).count() as u32,
    })
}

fn num_cpus_fallback() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4)
}

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "runner_coverage_gen.rs"]
mod coverage_gen;
