use super::*;
use crate::adapter::BenchmarkMetadata;
use crate::verifier::Verifier;
use serde_json::{json, Value};
use std::time::Duration;

fn fixture_task(id: &str, category: Option<&str>) -> TaskSpec {
    TaskSpec {
        task_id: id.into(),
        category: category.map(str::to_owned),
        instruction: String::new(),
        context: Value::Null,
        timeout: if id == "timeout" {
            Duration::ZERO
        } else {
            Duration::from_secs(5)
        },
    }
}

struct Measured(std::sync::atomic::AtomicUsize);

#[async_trait]
impl TaskRollout for Measured {
    async fn execute(&self, task: &TaskSpec) -> Result<Value, EvalError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match task.task_id.as_str() {
            "wait" => return std::future::pending().await,
            "rollout-error" => return Err(EvalError::TaskExecution("stop".into())),
            "combined" => tokio::time::sleep(Duration::from_secs(3)).await,
            "zero" => {
                return Ok(
                    json!({"task_id":"zero","total_turns":0,"usage":{"prompt_tokens":0,"completion_tokens":0,"estimated_cost":0.0}}),
                )
            }
            _ => {}
        }
        Ok(json!({"task_id":task.task_id,"total_turns":4,
            "usage":{"prompt_tokens":123,"completion_tokens":45,"estimated_cost":0.25}}))
    }
}

#[tokio::test(start_paused = true)]
async fn one_deadline_and_measured_usage_even_after_errors() {
    let record = Runner::new(RunnerConfig::default())
        .run(
            Arc::new(FixtureAdapter {
                ids: &[
                    "ok",
                    "verification-error",
                    "post-process-error",
                    "slow-verify",
                    "slow-post",
                    "combined",
                    "zero",
                    "rollout-error",
                ],
            }),
            Arc::new(Measured(0.into())),
        )
        .await
        .unwrap();
    for task in &record.tasks[..6] {
        assert_eq!(
            (
                task.agent_turns,
                task.tokens_input,
                task.tokens_output,
                task.cost_usd
            ),
            (4, 123, 45, 0.25)
        );
        assert!(task.turns_reported && task.tokens_reported && task.cost_reported);
    }
    let zero = &record.tasks[6];
    assert!(zero.turns_reported && zero.tokens_reported && zero.cost_reported);
    assert!(!record.tasks[7].tokens_reported && !record.tasks[7].cost_reported);
    let totals = record.metrics;
    assert_eq!(
        (
            totals.total_tokens_input,
            totals.total_tokens_output,
            totals.total_cost_usd
        ),
        (738, 270, 1.5)
    );
    assert_eq!((totals.tasks_with_tokens, totals.tasks_with_cost), (7, 7));
    for (i, phase) in [
        (3, "verification"),
        (4, "post-processing"),
        (5, "verification"),
    ] {
        assert_eq!(record.tasks[i].status, TaskStatus::Timeout);
        assert_eq!(
            record.tasks[i].outcome.detail,
            Some(format!("{phase} timed out"))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn strict_runner_stops_admission_and_drops_pending_siblings() {
    for (concurrency, ids) in [
        (1, &["rollout-error", "never", "never"][..]),
        (2, &["wait", "failed", "never"][..]),
    ] {
        let rollout = Arc::new(Measured(0.into()));
        let runner = Runner::new(RunnerConfig {
            concurrency,
            continue_on_error: false,
            ..Default::default()
        });
        let started = Instant::now();
        let err = runner
            .run(Arc::new(FixtureAdapter { ids }), rollout.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains(ids[concurrency as usize - 1]));
        assert_eq!(
            rollout.0.load(std::sync::atomic::Ordering::SeqCst),
            concurrency as usize
        );
        assert_eq!(started.elapsed(), Duration::ZERO);
    }
}

struct FixtureRollout;

#[async_trait]
impl TaskRollout for FixtureRollout {
    async fn execute(&self, task: &TaskSpec) -> Result<Value, EvalError> {
        match task.task_id.as_str() {
            "timeout" => std::future::pending().await,
            "rollout-error" => Err(EvalError::TaskExecution("fixture rollout error".into())),
            _ => Ok(json!({ "task_id": task.task_id })),
        }
    }
}

struct FixtureVerifier;

#[async_trait]
impl Verifier for FixtureVerifier {
    async fn verify(
        &self,
        task: &TaskSpec,
        state: &Value,
    ) -> Result<VerificationOutcome, EvalError> {
        assert!(!matches!(
            task.task_id.as_str(),
            "timeout" | "rollout-error"
        ));
        assert_eq!(state["task_id"], task.task_id);
        if matches!(task.task_id.as_str(), "slow-verify" | "combined") {
            tokio::time::sleep(Duration::from_secs(if task.task_id == "combined" {
                3
            } else {
                6
            }))
            .await;
        }
        if task.task_id == "verification-error" {
            Err(EvalError::TaskExecution(
                "fixture verification error".into(),
            ))
        } else {
            Ok(VerificationOutcome::pass())
        }
    }
}

struct FixtureAdapter {
    ids: &'static [&'static str],
}

#[async_trait]
impl BenchmarkAdapter for FixtureAdapter {
    fn metadata(&self) -> BenchmarkMetadata {
        BenchmarkMetadata {
            id: "coverage".into(),
            name: "Coverage fixture".into(),
            source: "in-memory".into(),
            version: "1".into(),
        }
    }

    async fn load_tasks(&self) -> Result<Vec<TaskSpec>, EvalError> {
        Ok(self.ids.iter().map(|id| fixture_task(id, None)).collect())
    }

    fn verifier(&self) -> Box<dyn Verifier> {
        Box::new(FixtureVerifier)
    }

    async fn post_process(
        &self,
        task: &TaskSpec,
        outcome: VerificationOutcome,
    ) -> Result<VerificationOutcome, EvalError> {
        assert!(outcome.passed);
        match task.task_id.as_str() {
            "verification-error" => panic!("post-processing ran after a verification error"),
            "post-process-error" => Err(EvalError::TaskExecution(
                "fixture post-process error".into(),
            )),
            "failed" => Ok(VerificationOutcome::fail("fixture rejected the result")),
            "slow-post" => {
                tokio::time::sleep(Duration::from_secs(6)).await;
                Ok(outcome)
            }
            _ => Ok(outcome),
        }
    }
}

#[tokio::test]
async fn task_errors_identify_the_stage_and_preserve_the_completed_verdict() {
    let execution_error = |message: &str| EvalError::TaskExecution(message.into()).to_string();
    let cases = [
        (
            "timeout",
            TaskStatus::Timeout,
            "timeout after 0ns".into(),
            false,
        ),
        (
            "rollout-error",
            TaskStatus::Error,
            execution_error("fixture rollout error"),
            false,
        ),
        (
            "verification-error",
            TaskStatus::Error,
            execution_error("fixture verification error"),
            false,
        ),
        (
            "post-process-error",
            TaskStatus::Error,
            execution_error("fixture post-process error"),
            true,
        ),
    ];

    for (id, status, message, verifier_passed) in cases {
        let result = run_one_task(
            Arc::new(FixtureAdapter { ids: &[] }),
            Arc::new(FixtureRollout),
            fixture_task(id, Some("fixture category")),
        )
        .await;

        assert_eq!(result.task_id, id);
        assert_eq!(result.category.as_deref(), Some("fixture category"));
        assert_eq!(
            std::mem::discriminant(&result.status),
            std::mem::discriminant(&status),
            "wrong status for {id}"
        );
        assert_eq!(result.error.as_deref(), Some(message.as_str()));
        assert_eq!(
            result.outcome.passed, verifier_passed,
            "wrong verdict for {id}"
        );
        assert_eq!(result.agent_turns, 0);
        assert_eq!(result.tokens_input, 0);
        assert_eq!(result.tokens_output, 0);
        assert!(result.cost_usd.abs() < f64::EPSILON);
    }
}

#[tokio::test]
async fn run_errors_on_empty_filtered_dataset() {
    const DATASETS: [&[&str]; 2] = [&[], &["ordinary-task"]];
    let runner = Runner::new(RunnerConfig {
        task_filter: Some("missing-task".into()),
        ..RunnerConfig::default()
    });
    for ids in DATASETS {
        let error = runner
            .run(Arc::new(FixtureAdapter { ids }), Arc::new(FixtureRollout))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            EvalError::DatasetLoad(ref message) if message.starts_with("no tasks after filter")
        ));
    }
}

#[tokio::test]
async fn strict_run_aborts_and_normal_runs_keep_dataset_order() {
    let adapter = Arc::new(FixtureAdapter {
        ids: &["passed", "failed", "rollout-error"],
    });
    let rollout = Arc::new(FixtureRollout);
    let mut runner = Runner::new(RunnerConfig {
        concurrency: 2,
        continue_on_error: false,
        ..RunnerConfig::default()
    });

    let passing = runner
        .run(
            Arc::new(FixtureAdapter { ids: &["passed"] }),
            Arc::clone(&rollout),
        )
        .await
        .unwrap();
    assert_eq!(passing.metrics.passed, 1);

    let error = runner
        .run(Arc::clone(&adapter), Arc::clone(&rollout))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        EvalError::TaskExecution(ref message) if message == "task failed status Failed: None"
    ));

    runner.config.continue_on_error = true;
    let record = runner.run(adapter, rollout).await.unwrap();
    let ids: Vec<_> = record
        .tasks
        .iter()
        .map(|task| task.task_id.as_str())
        .collect();
    assert_eq!(ids, ["passed", "failed", "rollout-error"]);
    assert!(matches!(record.tasks[0].status, TaskStatus::Passed));
    assert!(matches!(record.tasks[1].status, TaskStatus::Failed));
    assert!(!record.tasks[1].outcome.passed);
    assert_eq!(record.tasks[1].agent_turns, 0);
    assert!(!record.tasks[1].turns_reported);
    assert!(record.tasks[1].error.is_none());
    assert!(matches!(record.tasks[2].status, TaskStatus::Error));
    assert_eq!(record.metrics.passed, 1);
    assert_eq!(record.metrics.failed, 1);
    assert_eq!(record.metrics.error, 1);
}

#[test]
fn filters_match_ids_or_categories_before_applying_the_cap() {
    let mut tasks = vec![
        fixture_task("unrelated", None),
        fixture_task("other-task", Some("other category")),
        fixture_task("ID-Needle", None),
        fixture_task("category-match", Some("Terminal Tasks")),
        fixture_task("another-needle", Some("other")),
    ];

    apply_task_filters(&mut tasks, Some(2), Some(" , NEEDLE , tErMiNaL, "));
    let ids: Vec<_> = tasks.iter().map(|task| task.task_id.as_str()).collect();
    assert_eq!(ids, ["ID-Needle", "category-match"]);

    apply_task_filters(&mut tasks, None, Some(" , "));
    assert_eq!(tasks.len(), 2);

    apply_task_filters(&mut tasks, Some(0), None);
    assert!(tasks.is_empty());
}

#[test]
fn aggregation_counts_all_statuses_and_accumulates_usage() {
    let tasks: Vec<_> = [
        TaskStatus::Passed,
        TaskStatus::Failed,
        TaskStatus::Timeout,
        TaskStatus::Error,
        TaskStatus::Skipped,
    ]
    .into_iter()
    .zip(1_u64..)
    .map(|(status, n)| TaskResult {
        task_id: n.to_string(),
        category: None,
        outcome: if matches!(status, TaskStatus::Passed) {
            VerificationOutcome::pass()
        } else {
            VerificationOutcome::fail("fixture did not pass")
        },
        status,
        agent_turns: 0,
        turns_reported: false,
        tokens_reported: true,
        cost_reported: true,
        duration: Duration::from_millis(n),
        tokens_input: n * 2,
        tokens_output: n * 3,
        cost_usd: n as f64 * 0.25,
        error: None,
    })
    .collect();

    let metrics = aggregate_metrics(&tasks).unwrap();
    assert_eq!(metrics.total, 5);
    assert_eq!(metrics.passed, 1);
    assert_eq!(metrics.failed, 1);
    assert_eq!(metrics.timeout, 1);
    assert_eq!(metrics.error, 1);
    assert_eq!(metrics.skipped, 1);
    assert!((metrics.pass_at_1 - 0.2).abs() < f64::EPSILON);
    assert_eq!(metrics.total_duration, Duration::from_millis(15));
    assert_eq!(metrics.total_tokens_input, 30);
    assert_eq!(metrics.total_tokens_output, 45);
    assert!((metrics.total_cost_usd - 3.75).abs() < f64::EPSILON);

    let mut pair = tasks[..2].to_vec();
    for field in ["input tokens", "output tokens", "cost", "duration"] {
        pair.clone_from_slice(&tasks[..2]);
        match field {
            "input tokens" => {
                pair[0].tokens_input = u64::MAX;
                pair[1].tokens_input = 1;
            }
            "output tokens" => {
                pair[0].tokens_output = u64::MAX;
                pair[1].tokens_output = 1;
            }
            "cost" => pair.iter_mut().for_each(|t| t.cost_usd = f64::MAX),
            _ => pair[0].duration = Duration::MAX,
        }
        let error = aggregate_metrics(&pair).unwrap_err();
        assert!(error
            .to_string()
            .contains(&format!("aggregate {field} overflow")));
    }
}

#[test]
fn empty_aggregation_has_zero_pass_rate_and_usage() {
    let metrics = aggregate_metrics(&[]).unwrap();
    assert_eq!(metrics.total, 0);
    assert!(metrics.pass_at_1.abs() < f64::EPSILON);
    assert_eq!(metrics.total_duration, Duration::ZERO);
    assert_eq!(metrics.total_tokens_input, 0);
    assert_eq!(metrics.total_tokens_output, 0);
    assert!(metrics.total_cost_usd.abs() < f64::EPSILON);
}
