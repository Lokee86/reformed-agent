use super::*;

fn ok_event(output: Option<&str>, snippet: Option<&str>) -> CronCompletionEvent {
    let mut job = hermes_cron::CronJob::new("0 * * * *", "check inventory");
    job.name = Some("inventory".into());
    let mut ev = CronCompletionEvent::new(
        &job,
        "schedule",
        Ok(&hermes_core::AgentResult::default()),
    );
    ev.assistant_output = output.map(str::to_string);
    ev.assistant_snippet = snippet.map(str::to_string);
    ev
}

#[test]
fn cron_platform_delivery_text_applies_silent_marker_and_selection_rules() {
    for sample in [
        "",
        "   \t\r\n",
        "[SILENT] no-op",
        " [SILENT] No change",
        "[SILENT] nothing new",
        "[SILENT]\tquiet",
        "Checked.\n[SILENT]",
        "Checked.\r\n  [SILENT]  \r\n\r\n",
    ] {
        assert_eq!(
            cron_platform_delivery_text(&ok_event(Some(sample), Some("fallback"))),
            None,
            "expected suppression for {sample:?}"
        );
    }

    for sample in [
        "[SILENT] docs\nReal alert",
        "[SILENT]\nSecond line alert",
        "[silent]",
        "[SILENT].",
        "Status: [SILENT]",
    ] {
        assert_eq!(
            cron_platform_delivery_text(&ok_event(Some(sample), Some("[SILENT]"))),
            Some(sample.to_string()),
            "expected delivery for {sample:?}"
        );
    }
}

#[test]
fn cron_platform_delivery_text_preserves_snippet_fallback_and_failure_delivery() {
    assert_eq!(
        cron_platform_delivery_text(&ok_event(None, Some("Checked.\r\n[SILENT]\r\n"))),
        None
    );
    assert_eq!(
        cron_platform_delivery_text(&ok_event(None, Some("  Snippet alert  "))),
        Some("Snippet alert".to_string())
    );
    assert_eq!(cron_platform_delivery_text(&ok_event(None, None)), None);

    let mut job = hermes_cron::CronJob::new("0 * * * *", "check inventory");
    job.name = Some("inventory".into());
    let mut failed = CronCompletionEvent::new(&job, "schedule", Err(" [SILENT] runner crashed ".into()));
    failed.assistant_output = Some("[SILENT]".into());
    assert_eq!(
        cron_platform_delivery_text(&failed),
        Some("Cron job 'inventory' failed:\n[SILENT] runner crashed".to_string())
    );
}
