use std::collections::BTreeMap;

use hermes_cron::blueprints::{
    blueprint_slash_command, get_blueprint, resolve_blueprint_command, BlueprintCommandAction,
};
use hermes_cron::{CronJob, JobStatus};

#[test]
fn rendered_reminder_command_preserves_quotes_and_defaults_blank_delivery() {
    let bp = get_blueprint("custom-reminder").unwrap();
    let values = BTreeMap::from([
        ("what".to_string(), "Review \"workshop notes\"".to_string()),
        ("deliver".to_string(), String::new()),
    ]);
    let command = blueprint_slash_command(&bp, Some(&values));
    let args = command.strip_prefix("/blueprint ").unwrap();

    let BlueprintCommandAction::Filled(spec) = resolve_blueprint_command(args).unwrap() else {
        panic!("expected filled reminder");
    };
    assert_eq!(spec.prompt, "Remind the user: Review \"workshop notes\"");
    assert_eq!(spec.schedule, "0 14 * * *");
    assert_eq!(spec.deliver, "origin");
}

#[test]
fn custom_reminder_preserves_a_trailing_backslash() {
    let command = r"custom-reminder what=folder\";
    let BlueprintCommandAction::Filled(spec) = resolve_blueprint_command(command).unwrap() else {
        panic!("expected filled reminder");
    };
    assert_eq!(spec.prompt, "Remind the user: folder\\");
}

#[test]
fn legacy_jobs_default_to_active_without_a_due_time() {
    let job: CronJob = serde_json::from_value(serde_json::json!({
        "id": "workshop-reminder",
        "schedule": "* * * * *",
        "prompt": "Review notes",
        "created_at": "2026-11-30T09:00:00Z"
    }))
    .unwrap();

    assert_eq!(job.status, JobStatus::Active);
    assert!(!job.is_due(job.created_at));
}

#[test]
fn a_job_reschedules_until_its_repeat_limit() {
    let mut job = CronJob::new("* * * * *", "Review notes");
    job.repeat = Some(2);
    let now = job.created_at;

    assert!(job.mark_executed(now));
    assert_eq!(job.status, JobStatus::Active);
    let next_run = job.next_run.unwrap();
    assert!(next_run > now);

    assert!(!job.mark_executed(next_run));
    assert_eq!(job.run_count, 2);
    assert_eq!(job.status, JobStatus::Completed);
    assert!(job.next_run.is_none());
}
