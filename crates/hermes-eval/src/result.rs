//! Run / task result records for evaluation runs.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::adapter::BenchmarkMetadata;
use crate::verifier::VerificationOutcome;

/// Terminal state of a single evaluated task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Passed,
    Failed,
    Timeout,
    Error,
    Skipped,
}

/// Per-task result record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    pub task_id: String,
    pub category: Option<String>,
    pub status: TaskStatus,
    pub outcome: VerificationOutcome,
    pub agent_turns: u32,
    /// Older reports and rollouts without accounting cannot distinguish zero from unknown.
    #[serde(default)]
    pub turns_reported: bool,
    #[serde(default)]
    pub tokens_reported: bool,
    #[serde(default)]
    pub cost_reported: bool,
    pub duration: Duration,
    /// Tokens consumed by the agent across the rollout.
    pub tokens_input: u64,
    pub tokens_output: u64,
    /// Estimated cost in USD (based on `usage_pricing`).
    pub cost_usd: f64,
    pub error: Option<String>,
}

/// Aggregate metrics across all tasks in a run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AggregateMetrics {
    pub total: u32,
    pub passed: u32,
    pub failed: u32,
    pub timeout: u32,
    pub error: u32,
    pub skipped: u32,
    /// Pass@1 = passed / total.
    pub pass_at_1: f64,
    pub total_duration: Duration,
    pub total_tokens_input: u64,
    pub total_tokens_output: u64,
    pub total_cost_usd: f64,
    /// Totals are partial when fewer than `total` tasks supplied measurements.
    #[serde(default)]
    pub tasks_with_tokens: u32,
    #[serde(default)]
    pub tasks_with_cost: u32,
}

/// A complete evaluation run record. Written to disk for reproducibility
/// and to power `hermes bench compare`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub benchmark: BenchmarkMetadata,
    #[serde(with = "hermes_core::time::serde_utc")]
    pub started_at: Timestamp,
    #[serde(default, with = "hermes_core::time::serde_utc::option")]
    pub finished_at: Option<Timestamp>,
    /// Seed used for any randomised subsampling, for reproducibility.
    pub seed: u64,
    /// Concurrency level used for the rollout.
    pub concurrency: u32,
    /// Model identifier the agent was driven by, for provenance.
    pub model: String,
    pub tasks: Vec<TaskResult>,
    pub metrics: AggregateMetrics,
}
