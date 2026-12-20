//! Cron job definition and related types.

use jiff::tz::TimeZone;
use jiff::Timestamp;
use jiff_cron::{Schedule, TimeUnitSpec};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// JobStatus
// ---------------------------------------------------------------------------

/// Status of a cron job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// Job is active and will be scheduled.
    Active,
    /// Job is paused and will not be scheduled.
    Paused,
    /// Job has completed its repeat count.
    Completed,
    /// Job failed during its last execution.
    Failed,
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobStatus::Active => write!(f, "active"),
            JobStatus::Paused => write!(f, "paused"),
            JobStatus::Completed => write!(f, "completed"),
            JobStatus::Failed => write!(f, "failed"),
        }
    }
}

// ---------------------------------------------------------------------------
// ModelConfig
// ---------------------------------------------------------------------------

/// Optional model configuration override for a cron job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelConfig {
    /// Provider name override (e.g. "openai", "anthropic").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Model name override (e.g. "gpt-4o", "claude-3-5-sonnet").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

// ---------------------------------------------------------------------------
// DeliverTarget / DeliverConfig
// ---------------------------------------------------------------------------

/// Target platform for delivering cron job results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverTarget {
    /// Return results to the origin (caller).
    Origin,
    /// Deliver locally (e.g. write to file, log).
    Local,
    /// Deliver into the durable owner-scoped profile Inbox.
    Inbox,
    /// Deliver via Telegram.
    Telegram,
    /// Deliver via Discord.
    Discord,
    /// Deliver via Slack.
    Slack,
    /// Deliver via Email.
    Email,
    /// Deliver via WhatsApp.
    WhatsApp,
    /// Deliver via Signal.
    Signal,
    /// Deliver via Matrix.
    Matrix,
    /// Deliver via Mattermost.
    Mattermost,
    /// Deliver via DingTalk.
    DingTalk,
    /// Deliver via Feishu.
    Feishu,
    /// Deliver via WeCom.
    WeCom,
    /// Deliver via WeChat.
    Weixin,
    /// Deliver via BlueBubbles (iMessage).
    BlueBubbles,
    /// Deliver via SMS.
    Sms,
    /// Deliver via Home Assistant.
    HomeAssistant,
    /// Deliver via ntfy push notifications.
    Ntfy,
}

/// Delivery configuration for a cron job's results.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeliverConfig {
    /// The target platform for delivery.
    pub target: DeliverTarget,
    /// Platform-specific identifier (e.g. chat_id, channel, email address).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

// ---------------------------------------------------------------------------
// CronJob
// ---------------------------------------------------------------------------

/// A scheduled cron job that runs an agent prompt on a recurring basis.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CronJob {
    /// Unique identifier (UUID).
    pub id: String,
    /// Human-readable name for this job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Cron expression schedule (e.g. "0 9 * * *" for 9am daily). As in
    /// standard cron, when day of month and day of week are both restricted
    /// (neither is `*` or `?`), a day matching either runs the job.
    pub schedule: String,
    /// The prompt to send to the agent when this job fires.
    pub prompt: String,
    /// Skills to load for the agent (by name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    /// Optional model configuration override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelConfig>,
    /// Optional delivery configuration for results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliver: Option<DeliverConfig>,
    /// Current status of the job.
    #[serde(default = "default_job_status")]
    pub status: JobStatus,
    /// When this job was created.
    #[serde(with = "hermes_core::time::serde_utc")]
    pub created_at: Timestamp,
    /// The due time reserved before dispatch, independent of later schedule edits.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "hermes_core::time::serde_utc::option"
    )]
    pub scheduled_claim: Option<Timestamp>,
    /// Compare before saving an edit so a stale writer cannot undo a pause.
    #[serde(default)]
    pub revision: u64,
    /// When this job was last executed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "hermes_core::time::serde_utc::option"
    )]
    pub last_run: Option<Timestamp>,
    /// When this job is next scheduled to run.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "hermes_core::time::serde_utc::option"
    )]
    pub next_run: Option<Timestamp>,
    /// Maximum number of times to repeat this job (None = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<u32>,
    /// Number of times this job has been executed so far.
    #[serde(default)]
    pub run_count: u32,
    /// Optional script content to execute instead of an agent prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    /// Run in script-only mode (no LLM/agent loop), watchdog-style.
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_agent: bool,
    /// Optional per-job script timeout in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_timeout_seconds: Option<u64>,
    /// Optional shell override for script execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_shell: Option<String>,
    /// Optional absolute working directory for this scheduled run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// Optional source cron job IDs whose most recent output should be injected
    /// into this job prompt before execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_from: Option<Vec<String>>,
    /// Last assistant output captured from this job's most recent successful run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output: Option<String>,
    /// Recorded creator ownership and concrete tool-scope snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<crate::owner::CronJobOwner>,
}

fn default_job_status() -> JobStatus {
    JobStatus::Active
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl CronJob {
    /// Create a new CronJob with a generated UUID and the given schedule/prompt.
    pub fn new(schedule: impl Into<String>, prompt: impl Into<String>) -> Self {
        let schedule = schedule.into();
        let now = Timestamp::now();
        let next_run = Self::parse_next_run(&schedule, now);
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: None,
            schedule,
            prompt: prompt.into(),
            skills: None,
            model: None,
            deliver: None,
            status: JobStatus::Active,
            created_at: now,
            scheduled_claim: None,
            revision: 0,
            last_run: None,
            next_run,
            repeat: None,
            run_count: 0,
            script: None,
            no_agent: false,
            script_timeout_seconds: None,
            script_shell: None,
            workdir: None,
            context_from: None,
            last_output: None,
            owner: None,
        }
    }

    /// Attach a recorded creator owner to this cron job.
    pub fn with_owner(mut self, owner: crate::owner::CronJobOwner) -> Self {
        self.owner = Some(owner);
        self
    }

    /// Validate the cron job definition.
    ///
    /// Checks:
    /// - The schedule is a valid cron expression
    /// - The prompt is non-empty (or a script is provided)
    /// - The repeat value is not zero
    pub fn validate(&self) -> Result<(), String> {
        // Validate schedule
        if self.schedule.trim().is_empty() {
            return Err("Schedule expression cannot be empty".to_string());
        }
        if Self::parse_next_run(&self.schedule, Timestamp::now()).is_none() {
            return Err(format!(
                "Invalid cron schedule expression: '{}'",
                self.schedule
            ));
        }

        // Validate prompt or script
        if self.prompt.trim().is_empty() && self.script.as_ref().is_none_or(|s| s.trim().is_empty())
        {
            return Err("Either prompt or script must be non-empty".to_string());
        }
        if self.no_agent && self.script.as_ref().is_none_or(|s| s.trim().is_empty()) {
            return Err("no_agent mode requires non-empty script".to_string());
        }
        normalize_workdir(self.workdir.as_deref())?;

        // Validate repeat
        if let Some(repeat) = self.repeat {
            if repeat == 0 {
                return Err("Repeat count must be greater than zero if specified".to_string());
            }
        }

        if let Some(ref deliver) = self.deliver {
            if deliver.target == DeliverTarget::Inbox {
                if self.owner.is_none() {
                    return Err("Inbox delivery requires a recorded owner".to_string());
                }
                if deliver
                    .platform
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
                {
                    return Err("Inbox delivery does not allow a destination override".to_string());
                }
            }
        }

        Ok(())
    }

    /// Normalize path-like fields to their persisted canonical form.
    pub fn normalize_paths(&mut self) -> Result<(), String> {
        self.workdir = normalize_workdir(self.workdir.as_deref())?;
        Ok(())
    }

    /// Compute the next run time based on the cron schedule, starting from `after`.
    pub fn compute_next_run(&self, after: Timestamp) -> Option<Timestamp> {
        Self::parse_next_run(&self.schedule, after)
    }

    /// Parse a cron expression and return the next fire time after `after`.
    ///
    /// The `jiff-cron` crate requires 7-field format (sec min hour dom month dow year).
    /// If the user provides a 5-field expression (min hour dom month dow), we
    /// automatically prepend "0 " (run at second 0) and append " *" (any year).
    ///
    /// The `jiff-cron` crate runs a day only when both day fields match. Standard
    /// cron (POSIX crontab, Vixie cron, croniter as Hermes uses it) runs a day
    /// when either matches if both are restricted, so such a schedule is read
    /// as 2 schedules, one per day field, and the earlier run wins. A field is
    /// unrestricted when it is `*` or `?`, or, as croniter reads it, when it
    /// lists every value and the other day field's expression holds a `*`.
    fn parse_next_run(schedule: &str, after: Timestamp) -> Option<Timestamp> {
        let normalized = Self::normalize_cron_expr(schedule);
        let parse = |expression: &str| match expression.parse::<Schedule>() {
            Ok(sched) => Some(sched),
            Err(e) => {
                tracing::warn!("Failed to parse cron expression '{}': {}", expression, e);
                None
            }
        };
        let first_after = |sched: &Schedule| {
            sched
                .after(after.to_zoned(TimeZone::UTC))
                .next()
                .map(|at| at.timestamp())
        };
        let next = |expression: &str| Some(first_after(&parse(expression)?));
        let sched = parse(&normalized)?;
        // The day fields as written; 5-field weekdays are renamed when normalized.
        let written: Vec<&str> = schedule.split_whitespace().collect();
        let (day_written, weekday_written) = match written[..] {
            [_, _, day, _, weekday] => (day, weekday),
            [_, _, _, day, _, weekday, ..] => (day, weekday),
            _ => ("*", "*"),
        };
        let unrestricted = |field: &str, all: bool, other: &str| {
            matches!(field, "*" | "?") || (all && other.contains('*'))
        };
        if let [second, minute, hour, day, month, weekday, year] =
            normalized.split_whitespace().collect::<Vec<_>>()[..]
        {
            let day_all = sched.days_of_month().is_all();
            let weekday_all = sched.days_of_week().is_all();
            if !unrestricted(day_written, day_all, weekday_written)
                && !unrestricted(weekday_written, weekday_all, day_written)
            {
                let by_day = next(&format!("{second} {minute} {hour} {day} {month} * {year}"))?;
                let by_weekday = next(&format!(
                    "{second} {minute} {hour} * {month} {weekday} {year}"
                ))?;
                return by_day.into_iter().chain(by_weekday).min();
            }
        }
        first_after(&sched)
    }

    /// Normalize a cron expression to 7-field format.
    ///
    /// - 5 fields: `min hour dom month dow` -> `0 min hour dom month dow *`,
    ///   with standard cron's weekday numbers (0 to 7 from Sunday) written as
    ///   names, as the crate numbers them 1 to 7 from Sunday
    /// - 6 fields: `sec min hour dom month dow` -> `sec min hour dom month dow *`
    /// - 7 fields: already correct, return as-is
    fn normalize_cron_expr(expr: &str) -> String {
        let parts: Vec<&str> = expr.split_whitespace().collect();
        match parts.len() {
            5 => match standard_weekdays(parts[4]) {
                Some(days) => format!("0 {} {days} *", parts[..4].join(" ")),
                None => format!("0 {} *", expr.trim()),
            },
            6 => format!("{} *", expr.trim()),
            7 => expr.trim().to_string(),
            _ => expr.trim().to_string(),
        }
    }

    /// Check whether this job is due to run at the given time.
    pub fn is_due(&self, now: Timestamp) -> bool {
        if self.status != JobStatus::Active {
            return false;
        }
        match self.next_run {
            Some(next) => now >= next,
            None => false,
        }
    }

    /// Mark the job as having just been run: increment run_count, set last_run,
    /// and compute next_run. Returns false if the job has reached its repeat limit.
    pub fn mark_executed(&mut self, now: Timestamp) -> bool {
        self.run_count += 1;
        self.last_run = Some(now);

        // Check repeat limit
        if let Some(repeat) = self.repeat {
            if self.run_count >= repeat {
                self.status = JobStatus::Completed;
                self.next_run = None;
                return false;
            }
        }

        // Schedule next run
        self.next_run = self.compute_next_run(now);
        true
    }

    /// Mark the job as failed.
    pub fn mark_failed(&mut self) {
        self.status = JobStatus::Failed;
    }
}

/// A standard cron weekday field (`1-5`, `0,6`, `5-7`, `*/2`, `MON-FRI`) as
/// the `jiff-cron` crate's comma list of day names, or `None` to pass it through:
/// `*` and `?`, and anything this does not read (`L`, `#`), which the crate
/// then accepts or rejects itself.
fn standard_weekdays(field: &str) -> Option<String> {
    const NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    // 0 to 7, where 7 is Sunday again, so `5-7` is Friday to Sunday.
    let day = |text: &str| match text.parse::<usize>() {
        Ok(number) => (number <= 7).then_some(number),
        Err(_) => NAMES
            .iter()
            .position(|name| name.eq_ignore_ascii_case(text)),
    };
    if matches!(field, "*" | "?") {
        return None;
    }
    let mut days = [false; 7];
    for item in field.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((range, step)) => (range, step.parse::<usize>().ok().filter(|s| *s > 0)?),
            None => (item, 1),
        };
        let (first, last) = match range.split_once('-') {
            _ if range == "*" => (0, 6),
            Some((first, last)) => (day(first)?, day(last)?),
            // `1/2` runs from 1 to the end of the week.
            None if step > 1 => (day(range)?, 6),
            None => (day(range)?, day(range)?),
        };
        if first > last {
            return None;
        }
        for number in (first..=last).step_by(step) {
            days[number % 7] = true;
        }
    }
    let names: Vec<&str> = NAMES
        .iter()
        .zip(days)
        .filter_map(|(name, on)| on.then_some(*name))
        .collect();
    Some(names.join(","))
}

/// Normalize an optional per-job working directory.
///
/// A configured workdir must resolve to an existing absolute directory. Empty
/// strings clear the setting, and `~` expands through the same Hermes home-dir
/// resolution used elsewhere in this crate.
pub fn normalize_workdir(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let expanded = expand_tilde(trimmed)?;
    if !expanded.is_absolute() {
        return Err("workdir must be an absolute path".to_string());
    }

    let meta = std::fs::metadata(&expanded)
        .map_err(|_| format!("workdir does not exist: {}", expanded.display()))?;
    if !meta.is_dir() {
        return Err(format!(
            "workdir is not a directory: {}",
            expanded.display()
        ));
    }

    let canonical = std::fs::canonicalize(&expanded)
        .map_err(|e| format!("failed to resolve workdir {}: {e}", expanded.display()))?;
    Ok(Some(canonical.to_string_lossy().to_string()))
}

fn expand_tilde(raw: &str) -> Result<PathBuf, String> {
    if raw == "~" {
        return Ok(user_home_dir());
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return Ok(user_home_dir().join(rest));
    }
    if raw.starts_with('~') {
        return Err("workdir must use an absolute path; ~user expansion is not supported".into());
    }
    Ok(Path::new(raw).to_path_buf())
}

fn user_home_dir() -> PathBuf {
    user_home_dir_from(|k| std::env::var_os(k))
}

fn user_home_dir_from(lookup: impl Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    lookup("HOME")
        .or_else(|| lookup("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_job_new() {
        let job = CronJob::new("0 9 * * *", "Say hello");
        assert_eq!(job.status, JobStatus::Active);
        assert_eq!(job.run_count, 0);
        assert!(job.next_run.is_some());
        assert!(!job.id.is_empty());
    }

    #[test]
    fn restricted_day_of_month_and_day_of_week_fire_when_either_matches() {
        // Monday 16 November 2026; Friday 13 November has passed.
        let after: Timestamp = "2026-11-16T00:00:00Z".parse().unwrap();
        let next = |schedule: &str| {
            CronJob::new(schedule, "x")
                .compute_next_run(after)
                .unwrap_or_else(|| panic!("{schedule} does not parse"))
        };
        let day = |month, day| {
            jiff::civil::date(2026, month, day)
                .at(9, 0, 0, 0)
                .to_zoned(TimeZone::UTC)
                .unwrap()
                .timestamp()
        };
        // Both restricted: the 13th or a Friday, whichever comes first.
        assert_eq!(next("0 9 13 * 5"), day(11, 20));
        assert_eq!(next("0 9 17 * 5"), day(11, 17));
        assert_eq!(next("0 0 9 13 * Fri"), day(11, 20));
        // Only `*` (or `?`) leaves a field unrestricted; `*/1` restricts it.
        assert_eq!(next("0 9 */1 * 5"), day(11, 16));
        assert_eq!(next("0 9 13 * *"), day(12, 13));
        assert_eq!(next("0 9 13 * ?"), day(12, 13));
        assert_eq!(next("0 9 * * 5"), day(11, 20));
        assert_eq!(next("0 9 ? * 5"), day(11, 20));
        // As croniter, unlike POSIX: a field listing every value counts as
        // unrestricted when the other day field's expression holds a `*`.
        assert_eq!(next("0 9 1-31 * */2"), day(11, 17));
        assert_eq!(next("0 9 */2 * 0-6"), day(11, 17));
        assert_eq!(next("0 9 1-31 * 2"), day(11, 16));
    }

    #[test]
    fn five_field_weekdays_are_numbered_as_in_standard_cron() {
        use jiff::civil::Weekday::*;
        // The weekdays of the next 7 runs after Sunday 15 November 2026.
        let days = |schedule: &str| {
            let job = CronJob::new(schedule, "x");
            let mut at: Timestamp = "2026-11-15T12:00:00Z".parse().unwrap();
            let mut days = Vec::new();
            for _ in 0..7 {
                at = job
                    .compute_next_run(at)
                    .unwrap_or_else(|| panic!("{schedule} does not parse"));
                days.push(at.to_zoned(TimeZone::UTC).weekday());
            }
            days.sort_by_key(|day| day.to_sunday_zero_offset());
            days.dedup();
            days
        };
        assert_eq!(days("0 9 * * 1"), [Monday]);
        assert_eq!(days("0 9 * * 0"), [Sunday]);
        assert_eq!(days("0 9 * * 7"), [Sunday]);
        assert_eq!(
            days("15 10 * * 1-5"),
            [Monday, Tuesday, Wednesday, Thursday, Friday]
        );
        assert_eq!(days("0 9 * * 0,6"), [Sunday, Saturday]);
        assert_eq!(days("0 9 * * 5-7"), [Sunday, Friday, Saturday]);
        assert_eq!(days("0 9 * * */2"), [Sunday, Tuesday, Thursday, Saturday]);
        assert_eq!(days("0 9 * * 1-5/2"), [Monday, Wednesday, Friday]);
        assert_eq!(
            days("0 9 * * MON-FRI"),
            [Monday, Tuesday, Wednesday, Thursday, Friday]
        );
        assert_eq!(days("0 9 * * sun,Wed"), [Sunday, Wednesday]);
        assert_eq!(days("0 9 * * *").len(), 7);
        // Seconds-first forms are the `jiff-cron` crate's own and keep its numbers.
        assert_eq!(days("0 0 9 * * 2"), [Monday]);
    }

    #[test]
    fn test_validate_valid() {
        let job = CronJob::new("0 9 * * *", "Say hello");
        assert!(job.validate().is_ok());
    }

    #[test]
    fn test_validate_empty_schedule() {
        let mut job = CronJob::new("", "Say hello");
        job.schedule = "".to_string();
        assert!(job.validate().is_err());
    }

    #[test]
    fn test_validate_empty_prompt() {
        let mut job = CronJob::new("0 9 * * *", "");
        job.prompt = "".to_string();
        assert!(job.validate().is_err());
    }

    #[test]
    fn test_validate_zero_repeat() {
        let mut job = CronJob::new("0 9 * * *", "Say hello");
        job.repeat = Some(0);
        assert!(job.validate().is_err());
    }

    #[test]
    fn test_validate_no_agent_requires_script() {
        let mut job = CronJob::new("0 9 * * *", "Say hello");
        job.no_agent = true;
        job.script = None;
        assert!(job.validate().is_err());
    }

    #[test]
    fn test_is_due() {
        let job = CronJob::new("* * * * *", "Say hello");
        // A minutely job: next_run is in the next minute.
        // is_due returns true when now >= next_run, so it might not be due yet
        // if we just created it. Instead, verify that next_run is set and is
        // in the near future.
        assert!(job.next_run.is_some());
        let next = job.next_run.unwrap();
        // next_run should be within the next 2 minutes
        let diff = next.duration_since(Timestamp::now());
        let secs = diff.as_secs();
        assert!(
            (0..=120).contains(&secs),
            "next_run should be within the next 2 minutes, got {secs}s"
        );
    }

    #[test]
    fn test_is_due_paused() {
        let mut job = CronJob::new("* * * * *", "Say hello");
        job.status = JobStatus::Paused;
        assert!(!job.is_due(Timestamp::now()));
    }

    #[test]
    fn test_mark_executed_increments() {
        let mut job = CronJob::new("* * * * *", "Say hello");
        let now = Timestamp::now();
        let result = job.mark_executed(now);
        assert!(result);
        assert_eq!(job.run_count, 1);
        assert_eq!(job.last_run, Some(now));
        assert!(job.next_run.is_some());
    }

    #[test]
    fn test_mark_executed_repeat_limit() {
        let mut job = CronJob::new("* * * * *", "Say hello");
        job.repeat = Some(1);
        let now = Timestamp::now();
        let result = job.mark_executed(now);
        assert!(!result);
        assert_eq!(job.status, JobStatus::Completed);
        assert!(job.next_run.is_none());
    }

    #[test]
    fn test_mark_failed() {
        let mut job = CronJob::new("* * * * *", "Say hello");
        job.mark_failed();
        assert_eq!(job.status, JobStatus::Failed);
    }

    #[test]
    fn test_job_status_display() {
        assert_eq!(JobStatus::Active.to_string(), "active");
        assert_eq!(JobStatus::Paused.to_string(), "paused");
        assert_eq!(JobStatus::Completed.to_string(), "completed");
        assert_eq!(JobStatus::Failed.to_string(), "failed");
    }

    #[test]
    fn test_serde_roundtrip() {
        let job = CronJob::new("0 9 * * *", "Say hello");
        let json = serde_json::to_string(&job).unwrap();
        let parsed: CronJob = serde_json::from_str(&json).unwrap();
        assert_eq!(job, parsed);
    }

    #[test]
    fn job_without_a_saved_status_or_run_time_defaults_to_active_and_waits() {
        let mut job: CronJob = serde_json::from_value(serde_json::json!({
            "id": "zihuatanejo-reminder",
            "schedule": "0 9 * * *",
            "prompt": "Check the tide tables",
            "created_at": "2026-11-16T08:00:00Z"
        }))
        .unwrap();
        let before = "2026-11-16T08:59:59Z".parse().unwrap();
        let due = "2026-11-16T09:00:00Z".parse().unwrap();
        assert_eq!(job.status, JobStatus::Active);
        assert_eq!(job.run_count, 0);
        assert_eq!(job.next_run, None);
        assert!(!job.is_due(due));

        job.next_run = Some(due);
        assert!(!job.is_due(before));
        assert!(job.is_due(due));
    }

    #[test]
    fn test_normalize_workdir_empty_returns_none() {
        assert_eq!(normalize_workdir(None).unwrap(), None);
        assert_eq!(normalize_workdir(Some("  ")).unwrap(), None);
    }

    #[test]
    fn test_normalize_workdir_rejects_relative_and_named_home_paths() {
        let err = normalize_workdir(Some("relative/path")).unwrap_err();
        assert!(err.contains("absolute path"));
        let err = normalize_workdir(Some("~someone/path")).unwrap_err();
        assert!(err.contains("~user expansion is not supported"));
    }

    #[test]
    fn test_normalize_workdir_accepts_existing_absolute_dir() {
        let dir = tempfile::tempdir().unwrap();
        let normalized = normalize_workdir(Some(&dir.path().to_string_lossy())).unwrap();
        assert_eq!(
            normalized,
            Some(
                std::fs::canonicalize(dir.path())
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            )
        );
    }

    #[test]
    fn test_normalize_workdir_rejects_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.txt");
        std::fs::write(&file, "hi").unwrap();
        let err = normalize_workdir(Some(&file.to_string_lossy())).unwrap_err();
        assert!(err.contains("not a directory"));
    }

    #[test]
    fn test_dow_reversed_range_and_tilde_home_expansion() {
        let _lock = crate::test_env_lock();
        assert_eq!(standard_weekdays("5-1"), None);
        assert_eq!(expand_tilde("~").unwrap(), user_home_dir());
        assert_eq!(expand_tilde("~/sub").unwrap(), user_home_dir().join("sub"));
        assert_eq!(
            user_home_dir_from(|k| (k == "HOME").then(|| std::ffi::OsString::from("/home/u"))),
            PathBuf::from("/home/u")
        );
        assert_eq!(
            user_home_dir_from(|k| (k == "USERPROFILE").then(|| std::ffi::OsString::from("C:\\u"))),
            PathBuf::from("C:\\u")
        );
        assert_eq!(user_home_dir_from(|_| None), PathBuf::from("."));
    }

    #[test]
    fn test_validate_inbox_delivery_requires_owner_and_forbids_override() {
        let mut ownerless = CronJob::new("0 9 * * *", "Digest");
        ownerless.deliver = Some(DeliverConfig {
            target: DeliverTarget::Inbox,
            platform: None,
        });
        assert!(ownerless
            .validate()
            .unwrap_err()
            .contains("requires a recorded owner"));

        let mut overridden = ownerless.with_owner(crate::owner::CronJobOwner::local_cli(vec![
            "read_file".into(),
        ]));
        overridden.deliver = Some(DeliverConfig {
            target: DeliverTarget::Inbox,
            platform: Some("victim-chat".into()),
        });
        assert!(overridden
            .validate()
            .unwrap_err()
            .contains("destination override"));

        overridden.deliver = Some(DeliverConfig {
            target: DeliverTarget::Inbox,
            platform: None,
        });
        assert!(overridden.validate().is_ok());

        let json = serde_json::to_string(&DeliverTarget::Inbox).unwrap();
        assert_eq!(json, "\"inbox\"");
        let parsed: DeliverTarget = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, DeliverTarget::Inbox);
    }
}
