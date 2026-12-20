//! Real [`CronjobBackend`] implementation backed by [`CronScheduler`].
//!
//! This backend bridges the `cronjob` agent tool (from `hermes-tools`) to the
//! live scheduler in `hermes-cron`. When wired in the binary layer, the
//! agent's tool call immediately creates / lists / pauses / resumes / removes
//! / runs real cron jobs instead of returning a "pending" envelope.

use std::path::{Component, Path};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use hermes_core::time::rfc3339_z;
use hermes_core::ToolError;
use hermes_tools::tools::cronjob::CronjobBackend;

use crate::job::{CronJob, JobStatus};
use crate::scheduler::{CronError, CronScheduler};

/// A [`CronjobBackend`] that delegates to a running [`CronScheduler`].
pub struct ScheduledCronjobBackend {
    scheduler: Arc<CronScheduler>,
    run_refusal: Option<String>,
    creator: Option<crate::CronJobOwner>,
}

impl ScheduledCronjobBackend {
    pub fn new(scheduler: Arc<CronScheduler>) -> Self {
        Self {
            scheduler,
            run_refusal: None,
            creator: None,
        }
    }

    /// Bind the trusted caller at registration. Never take ownership from tool arguments.
    pub fn with_creator(mut self, creator: crate::CronJobOwner) -> Self {
        self.creator = Some(creator);
        self
    }

    /// Refuse the `run` action with `reason`; the other actions are unchanged.
    pub fn refusing_run(mut self, reason: impl Into<String>) -> Self {
        self.run_refusal = Some(reason.into());
        self
    }

    pub fn scheduler(&self) -> &Arc<CronScheduler> {
        &self.scheduler
    }

    async fn validate_context_refs_exist(&self, refs: &[String]) -> Result<(), ToolError> {
        for ref_id in refs {
            if self.scheduler.get_job(ref_id).await.is_none() {
                return Err(ToolError::InvalidParams(format!(
                    "context_from job '{}' not found. Use cronjob(action='list') to inspect available jobs.",
                    ref_id
                )));
            }
        }
        Ok(())
    }
}

fn normalize_context_from_refs(raw: &Value) -> Result<Option<Vec<String>>, ToolError> {
    match raw {
        Value::Null => Ok(None),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(vec![trimmed.to_string()]))
            }
        }
        Value::Array(arr) => {
            let mut refs = Vec::new();
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    ToolError::InvalidParams(
                        "context_from array values must be strings".to_string(),
                    )
                })?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    refs.push(trimmed.to_string());
                }
            }
            if refs.is_empty() {
                Ok(None)
            } else {
                Ok(Some(refs))
            }
        }
        _ => Err(ToolError::InvalidParams(
            "context_from must be a string, array of strings, or null".to_string(),
        )),
    }
}

fn parse_context_from_create(raw: Option<&Value>) -> Result<Option<Vec<String>>, ToolError> {
    match raw {
        Some(v) => normalize_context_from_refs(v),
        None => Ok(None),
    }
}

fn parse_context_from_update(
    raw: Option<&Value>,
) -> Result<Option<Option<Vec<String>>>, ToolError> {
    match raw {
        Some(v) => Ok(Some(normalize_context_from_refs(v)?)),
        None => Ok(None),
    }
}

fn normalize_workdir_value(raw: &Value) -> Result<Option<String>, ToolError> {
    match raw {
        Value::Null => Ok(None),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        _ => Err(ToolError::InvalidParams(
            "workdir must be an absolute path string or null".to_string(),
        )),
    }
}

fn windows_absolute_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn validate_tool_script_reference(script: &str) -> Result<(), ToolError> {
    let trimmed = script.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Ok(());
    }
    let path = Path::new(trimmed);
    // A root or prefix leaves scripts/. On Windows this covers `\x`, `/x`,
    // `C:x`, `C:\x`, UNC and `\\?\` forms; `is_absolute` misses `\x`, `/x`
    // and `C:x`.
    if trimmed.starts_with('~')
        || windows_absolute_path(trimmed)
        || path
            .components()
            .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        return Err(ToolError::InvalidParams(
            "cron script must be an inline script or a relative path under Hermes scripts/"
                .to_string(),
        ));
    }
    // `..\` is checked as text because a backslash is no separator on Unix.
    if path.components().any(|c| matches!(c, Component::ParentDir)) || trimmed.contains("..\\") {
        return Err(ToolError::InvalidParams(
            "cron script path traversal escapes Hermes scripts/".to_string(),
        ));
    }
    Ok(())
}

fn parse_workdir_create(raw: Option<&Value>) -> Result<Option<String>, ToolError> {
    match raw {
        Some(v) => normalize_workdir_value(v),
        None => Ok(None),
    }
}

fn parse_workdir_update(raw: Option<&Value>) -> Result<Option<Option<String>>, ToolError> {
    match raw {
        Some(v) => Ok(Some(normalize_workdir_value(v)?)),
        None => Ok(None),
    }
}

fn cron_err_to_tool(e: CronError) -> ToolError {
    match e {
        CronError::JobNotFound(id) => {
            ToolError::ExecutionFailed(format!("cron job not found: {}", id))
        }
        CronError::InvalidJob(msg) => {
            ToolError::InvalidParams(format!("invalid cron job: {}", msg))
        }
        CronError::JobAlreadyExists(id) => {
            ToolError::ExecutionFailed(format!("cron job already exists: {}", id))
        }
        other => ToolError::ExecutionFailed(other.to_string()),
    }
}

#[async_trait]
impl CronjobBackend for ScheduledCronjobBackend {
    async fn create(
        &self,
        name: &str,
        schedule: &str,
        task: &str,
        toolset: Option<&str>,
        context_from: Option<&Value>,
        script: Option<&str>,
        no_agent: Option<bool>,
        workdir: Option<&Value>,
    ) -> Result<String, ToolError> {
        let mut job = CronJob::new(schedule, task);
        if !name.trim().is_empty() {
            job.name = Some(name.to_string());
        }
        if let Some(ts) = toolset.filter(|s| !s.trim().is_empty()) {
            // Toolset arrives as a simple name; store it as a single-skill hint.
            job.skills = Some(vec![ts.to_string()]);
        }
        if let Some(script) = script {
            let trimmed = script.trim();
            if !trimmed.is_empty() {
                validate_tool_script_reference(trimmed)?;
                job.script = Some(trimmed.to_string());
            }
        }
        if let Some(no_agent) = no_agent {
            job.no_agent = no_agent;
        }
        job.workdir = parse_workdir_create(workdir)?;
        let context_from = parse_context_from_create(context_from)?;
        if let Some(ref refs) = context_from {
            self.validate_context_refs_exist(refs).await?;
        }
        job.context_from = context_from.clone();
        let creator = self.creator.as_ref().ok_or_else(|| {
            ToolError::ExecutionFailed(
                "This session has no authorised cron creator. Create the job from the local CLI."
                    .into(),
            )
        })?;
        crate::validate_owner_identity_and_delivery(Some(creator), job.deliver.as_ref())
            .map_err(cron_err_to_tool)?;
        if (job.no_agent || job.script.is_some()) && !creator.is_local_cli() {
            return Err(ToolError::InvalidParams(
                "Script jobs require a local CLI creator".into(),
            ));
        }
        job.owner = Some(creator.clone());

        let id = self
            .scheduler
            .create_job(job)
            .await
            .map_err(cron_err_to_tool)?;

        Ok(json!({
            "action": "created",
            "id": id,
            "name": name,
            "schedule": schedule,
            "task": task,
            "toolset": toolset,
            "script": script,
            "no_agent": no_agent.unwrap_or(false),
            "workdir": self.scheduler.get_job(&id).await.and_then(|j| j.workdir),
            "context_from": context_from,
        })
        .to_string())
    }

    async fn list(&self) -> Result<String, ToolError> {
        let jobs = self.scheduler.list_jobs().await;
        let rendered: Vec<_> = jobs
            .iter()
            .map(|j| {
                json!({
                    "id": j.id,
                    "name": j.name,
                    "schedule": j.schedule,
                    "prompt": j.prompt,
                    "status": j.status.to_string(),
                    "next_run": j.next_run.map(rfc3339_z),
                    "last_run": j.last_run.map(rfc3339_z),
                    "run_count": j.run_count,
                    "workdir": j.workdir,
                    "context_from": j.context_from,
                })
            })
            .collect();
        Ok(json!({
            "action": "list",
            "count": rendered.len(),
            "jobs": rendered,
        })
        .to_string())
    }

    async fn update(
        &self,
        id: &str,
        schedule: Option<&str>,
        task: Option<&str>,
        enabled: Option<bool>,
        context_from: Option<&Value>,
        script: Option<&str>,
        no_agent: Option<bool>,
        workdir: Option<&Value>,
    ) -> Result<String, ToolError> {
        let mut job = self
            .scheduler
            .get_job(id)
            .await
            .ok_or_else(|| ToolError::ExecutionFailed(format!("cron job not found: {}", id)))?;

        if let Some(s) = schedule {
            job.schedule = s.to_string();
            job.next_run = None;
        }
        if let Some(t) = task {
            job.prompt = t.to_string();
        }
        if let Some(script) = script {
            let trimmed = script.trim();
            if !trimmed.is_empty() {
                validate_tool_script_reference(trimmed)?;
            }
            job.script = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(no_agent) = no_agent {
            job.no_agent = no_agent;
        }
        if let Some(workdir_update) = parse_workdir_update(workdir)? {
            job.workdir = workdir_update;
        }
        if let Some(context_update) = parse_context_from_update(context_from)? {
            if let Some(ref refs) = context_update {
                self.validate_context_refs_exist(refs).await?;
            }
            job.context_from = context_update;
        }
        if let Some(en) = enabled {
            job.status = if en {
                JobStatus::Active
            } else {
                JobStatus::Paused
            };
            if matches!(job.status, JobStatus::Active) {
                job.next_run = job.compute_next_run(jiff::Timestamp::now());
            }
        }

        self.scheduler
            .update_job(id, job)
            .await
            .map_err(cron_err_to_tool)?;

        Ok(json!({
            "action": "updated",
            "id": id,
            "workdir": self.scheduler.get_job(id).await.and_then(|j| j.workdir),
            "context_from": self.scheduler.get_job(id).await.and_then(|j| j.context_from),
        })
        .to_string())
    }

    async fn pause(&self, id: &str) -> Result<String, ToolError> {
        self.scheduler
            .pause_job(id)
            .await
            .map_err(cron_err_to_tool)?;
        Ok(json!({"action": "paused", "id": id}).to_string())
    }

    async fn resume(&self, id: &str) -> Result<String, ToolError> {
        self.scheduler
            .resume_job(id)
            .await
            .map_err(cron_err_to_tool)?;
        Ok(json!({"action": "resumed", "id": id}).to_string())
    }

    async fn remove(&self, id: &str) -> Result<String, ToolError> {
        self.scheduler
            .remove_job(id)
            .await
            .map_err(cron_err_to_tool)?;
        Ok(json!({"action": "removed", "id": id}).to_string())
    }

    async fn run(&self, id: &str) -> Result<String, ToolError> {
        if let Some(reason) = &self.run_refusal {
            return Err(ToolError::ExecutionFailed(reason.clone()));
        }
        let res = self.scheduler.run_job(id).await.map_err(cron_err_to_tool)?;
        let last_text = res
            .messages
            .iter()
            .rev()
            .find_map(|m| {
                matches!(m.role, hermes_core::MessageRole::Assistant)
                    .then(|| m.content.clone())
                    .flatten()
            })
            .unwrap_or_default();
        Ok(json!({
            "action": "ran",
            "id": id,
            "finished_naturally": res.finished_naturally,
            "turns": res.total_turns,
            "output": last_text,
        })
        .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;
    use tempfile::tempdir;

    use crate::cli_support::cron_scheduler_for_data_dir;

    #[tokio::test]
    async fn create_requires_a_trusted_creator_and_round_trips_the_scope() {
        let dir = tempdir().unwrap();
        let scheduler = Arc::new(cron_scheduler_for_data_dir(dir.path().to_owned()));
        let backend = ScheduledCronjobBackend::new(scheduler.clone());
        let create = async |backend: &ScheduledCronjobBackend| {
            backend
                .create(
                    "daily",
                    "0 * * * *",
                    "summarise",
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
        };
        assert!(create(&backend).await.is_err());
        assert!(scheduler.list_jobs().await.is_empty());
        let owner = crate::CronJobOwner::local_cli(vec!["read_file".into()]);
        let response: Value =
            serde_json::from_str(&create(&backend.with_creator(owner.clone())).await.unwrap())
                .unwrap();
        let other = cron_scheduler_for_data_dir(dir.path().to_owned());
        other.load_persisted_jobs().await.unwrap();
        let job = other
            .get_job(response["id"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(
            crate::validate_owner_identity_and_delivery(job.owner.as_ref(), job.deliver.as_ref())
                .unwrap(),
            &owner
        );
    }

    fn make_backend() -> ScheduledCronjobBackend {
        let dir = tempdir().expect("tempdir");
        let scheduler = Arc::new(cron_scheduler_for_data_dir(dir.path().to_path_buf()));
        ScheduledCronjobBackend::new(scheduler)
            .with_creator(crate::CronJobOwner::local_cli(vec!["read_file".into()]))
    }

    #[tokio::test]
    async fn refusing_run_refuses_before_any_job_runs() {
        let backend = make_backend().refusing_run("no runs here");
        let err = backend.run("missing").await.expect_err("refused");
        assert_eq!(err.to_string(), "Tool execution failed: no runs here");
    }

    #[test]
    fn normalize_context_from_string_and_array() {
        let single = normalize_context_from_refs(&json!("abc123")).expect("single");
        assert_eq!(single, Some(vec!["abc123".to_string()]));

        let many = normalize_context_from_refs(&json!(["a", " b ", ""])).expect("array");
        assert_eq!(many, Some(vec!["a".to_string(), "b".to_string()]));

        let empty = normalize_context_from_refs(&json!(["", " "])).expect("empty");
        assert_eq!(empty, None);
    }

    #[test]
    fn parse_context_from_update_preserves_tristate() {
        assert!(parse_context_from_update(None).expect("none").is_none());
        assert_eq!(
            parse_context_from_update(Some(&json!(""))).expect("clear"),
            Some(None)
        );
        assert_eq!(
            parse_context_from_update(Some(&json!(["a"]))).expect("set"),
            Some(Some(vec!["a".to_string()]))
        );
    }

    #[tokio::test]
    async fn invalid_tool_edits_preserve_the_cron_job_and_resume_recomputes_its_schedule() {
        const CHILD: &str = "HERMES_CRON_BACKEND_EDIT_TEST_HOME";
        let Some(home) = std::env::var_os(CHILD) else {
            let profile = tempdir().expect("fixture home");
            let mut child =
                std::process::Command::new(std::env::current_exe().expect("test binary"));
            child
                .env_clear()
                .env(CHILD, profile.path())
                .env("HERMES_HOME", profile.path())
                .env("HERMES_MANAGED_DIR", profile.path().join("managed"))
                .args([
                    "--exact",
                    "backend::tests::invalid_tool_edits_preserve_the_cron_job_and_resume_recomputes_its_schedule",
                ]);
            if let Some(path) = std::env::var_os("LLVM_PROFILE_FILE") {
                child.env(
                    "LLVM_PROFILE_FILE",
                    std::path::absolute(path).expect("absolute LLVM profile path"),
                );
            }
            let output = child.output().expect("isolated backend test");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "{output:?}"
            );
            return;
        };
        let data_dir = std::path::PathBuf::from(home).join("cron");
        let scheduler = Arc::new(cron_scheduler_for_data_dir(data_dir.clone()));
        let backend = ScheduledCronjobBackend::new(scheduler.clone())
            .with_creator(crate::CronJobOwner::local_cli(vec!["read_file".into()]));
        for (context, workdir, schedule, message) in [
            (
                Some(json!(["missing"])),
                None,
                "0 * * * *",
                "job 'missing' not found",
            ),
            (
                Some(json!(["job", 0])),
                None,
                "0 * * * *",
                "values must be strings",
            ),
            (
                Some(json!(false)),
                None,
                "0 * * * *",
                "must be a string, array",
            ),
            (
                None,
                Some(json!(42)),
                "0 * * * *",
                "workdir must be an absolute path",
            ),
            (None, None, "invalid", "invalid cron job"),
        ] {
            let error = backend
                .create(
                    "report",
                    schedule,
                    "summarise",
                    None,
                    context.as_ref(),
                    None,
                    None,
                    workdir.as_ref(),
                )
                .await
                .expect_err("invalid creation");
            assert!(matches!(error, ToolError::InvalidParams(s) if s.contains(message)));
        }
        assert_eq!(scheduler.list_jobs().await.len(), 0);

        let created = backend
            .create(
                "report",
                "0 * * * *",
                "summarise",
                Some("reports"),
                Some(&json!(" ")),
                None,
                None,
                Some(&json!(" ")),
            )
            .await
            .expect("create job");
        let created: Value = serde_json::from_str(&created).expect("created job");
        let id = created["id"].as_str().expect("job ID");
        backend.pause(id).await.expect("pause job");
        let error = backend.pause(id).await.expect_err("job is already paused");
        assert!(matches!(error, ToolError::ExecutionFailed(s) if s.contains("is paused")));

        let error = backend
            .update(
                id,
                Some("15 * * * *"),
                Some("replacement"),
                Some(true),
                Some(&json!("missing")),
                None,
                None,
                None,
            )
            .await
            .expect_err("unknown context source");
        assert!(
            matches!(error, ToolError::InvalidParams(s) if s.contains("job 'missing' not found"))
        );
        let unchanged = scheduler.get_job(id).await.expect("unchanged job");
        assert_eq!(unchanged.status, JobStatus::Paused);
        assert_eq!(unchanged.schedule, "0 * * * *");
        assert_eq!(unchanged.prompt, "summarise");
        let reopened = cron_scheduler_for_data_dir(data_dir);
        reopened
            .load_persisted_jobs()
            .await
            .expect("load paused job");
        let saved = reopened.get_job(id).await.expect("saved paused job");
        assert_eq!(saved.status, unchanged.status);
        assert_eq!(saved.schedule, unchanged.schedule);
        assert_eq!(saved.prompt, unchanged.prompt);

        let before_update = jiff::Timestamp::now();
        backend
            .update(
                id,
                Some("15 * * * *"),
                None,
                Some(true),
                None,
                None,
                None,
                None,
            )
            .await
            .expect("resume job with amended schedule");
        let after_update = jiff::Timestamp::now();
        reopened
            .load_persisted_jobs()
            .await
            .expect("load resumed job");
        let saved = reopened.get_job(id).await.expect("saved job");
        assert_eq!(saved.status, JobStatus::Active);
        assert_eq!(saved.schedule, "15 * * * *");
        let next_run = saved.next_run.expect("resume must schedule the next run");
        let utc = next_run.to_zoned(jiff::tz::TimeZone::UTC);
        assert_eq!((utc.minute(), utc.second()), (15, 0));
        assert!(next_run > before_update);
        assert!(next_run <= after_update + jiff::SignedDuration::from_secs(3_600));
        assert_eq!(saved.skills, Some(vec!["reports".into()]));
        assert_eq!(saved.context_from, None);
        assert_eq!(saved.workdir, None);

        let error = backend.remove("missing").await.expect_err("unknown job");
        assert!(
            matches!(error, ToolError::ExecutionFailed(s) if s == "cron job not found: missing")
        );
    }

    #[tokio::test]
    async fn create_and_update_context_from_roundtrip() {
        let backend = make_backend();
        let scheduler = backend.scheduler().clone();

        let source_id = scheduler
            .create_job(CronJob::new("0 * * * *", "collect source"))
            .await
            .expect("create source");

        let created = backend
            .create(
                "consumer",
                "0 * * * *",
                "consume context",
                None,
                Some(&json!(source_id.clone())),
                None,
                None,
                None,
            )
            .await
            .expect("create");
        let created_v: serde_json::Value = serde_json::from_str(&created).expect("json");
        let consumer_id = created_v.get("id").and_then(|v| v.as_str()).expect("id");

        let loaded = scheduler.get_job(consumer_id).await.expect("consumer job");
        assert_eq!(loaded.context_from, Some(vec![source_id.clone()]));

        backend
            .update(
                consumer_id,
                None,
                None,
                None,
                Some(&json!([source_id.clone()])),
                None,
                None,
                None,
            )
            .await
            .expect("update set");
        let loaded = scheduler
            .get_job(consumer_id)
            .await
            .expect("consumer after set");
        assert_eq!(loaded.context_from, Some(vec![source_id.clone()]));

        backend
            .update(
                consumer_id,
                None,
                None,
                None,
                Some(&json!([])),
                None,
                None,
                None,
            )
            .await
            .expect("update clear");
        let loaded = scheduler
            .get_job(consumer_id)
            .await
            .expect("consumer after clear");
        assert_eq!(loaded.context_from, None);
    }

    #[tokio::test]
    async fn create_and_update_workdir_roundtrip() {
        let backend = make_backend();
        let scheduler = backend.scheduler().clone();
        let workdir = tempdir().expect("workdir");

        let created = backend
            .create(
                "consumer",
                "0 * * * *",
                "consume context",
                None,
                None,
                None,
                None,
                Some(&json!(workdir.path().to_string_lossy().to_string())),
            )
            .await
            .expect("create");
        let created_v: serde_json::Value = serde_json::from_str(&created).expect("json");
        let job_id = created_v.get("id").and_then(|v| v.as_str()).expect("id");

        let loaded = scheduler.get_job(job_id).await.expect("job");
        assert_eq!(
            loaded.workdir,
            Some(
                std::fs::canonicalize(workdir.path())
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            )
        );

        backend
            .update(job_id, None, None, None, None, None, None, Some(&json!("")))
            .await
            .expect("clear");
        let loaded = scheduler.get_job(job_id).await.expect("job");
        assert_eq!(loaded.workdir, None);
    }

    #[tokio::test]
    async fn create_rejects_absolute_tool_script() {
        let backend = make_backend();
        let err = backend
            .create(
                "bad",
                "0 * * * *",
                "task",
                None,
                None,
                Some("/tmp/evil.py"),
                None,
                None,
            )
            .await
            .expect_err("reject absolute");
        assert!(err.to_string().contains("relative path"));
    }

    #[test]
    fn tool_script_reference_rejects_paths_that_leave_scripts_dir() {
        for script in ["/tmp/evil.py", "~/evil.py", r"C:\evil.py", "C:/evil.py"] {
            let err = validate_tool_script_reference(script).expect_err(script);
            assert!(err.to_string().contains("relative path"), "{script}: {err}");
        }
        for script in ["..", "../evil.py", "nested/../../evil.py", r"..\evil.py"] {
            let err = validate_tool_script_reference(script).expect_err(script);
            assert!(err.to_string().contains("traversal"), "{script}: {err}");
        }
        for script in ["watchdog.py", "nested/watchdog.sh", "echo ok"] {
            validate_tool_script_reference(script).expect(script);
        }
    }

    #[cfg(windows)]
    #[test]
    fn tool_script_reference_rejects_windows_rooted_drive_unc_and_verbatim_paths() {
        for script in [
            r"\evil.py",
            "C:evil.py",
            r"\\server\share\evil.py",
            r"\\?\C:\evil.py",
            r"\\.\C:\evil.py",
            r"\\?\UNC\server\share\evil.py",
        ] {
            let err = validate_tool_script_reference(script).expect_err(script);
            assert!(err.to_string().contains("relative path"), "{script}: {err}");
        }
    }

    #[tokio::test]
    async fn null_inputs_already_exists_error_and_missing_update_are_handled() {
        assert_eq!(normalize_context_from_refs(&Value::Null).unwrap(), None);
        assert_eq!(normalize_workdir_value(&Value::Null).unwrap(), None);
        assert!(matches!(
            cron_err_to_tool(CronError::JobAlreadyExists("dup-1".into())),
            ToolError::ExecutionFailed(msg) if msg.contains("cron job already exists: dup-1")
        ));

        let backend = make_backend();
        let err = backend
            .update("missing-id", None, None, None, None, None, None, None)
            .await
            .expect_err("missing job");
        assert!(matches!(
            err,
            ToolError::ExecutionFailed(msg) if msg.contains("cron job not found: missing-id")
        ));
    }
}
