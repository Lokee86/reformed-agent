//! Write Hermes `cron/jobs.json` jobs as paused Reformed jobs, one file each.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use hermes_cron::CronJob;
use serde_json::Value;

use super::document::read_document;
use super::{cron, present, source, Run, Source};

const JOBS: &str = "cron/jobs.json";

/// Jobs written and skipped, with one detail line per job in order.
#[derive(Default)]
struct Tally {
    written: usize,
    skipped: usize,
    details: Vec<String>,
}

impl Tally {
    fn record(&mut self, label: &str, outcome: Result<String, String>) {
        match outcome {
            Ok(note) => {
                self.written += 1;
                self.details.push(format!("  job {label}: {note}"));
            }
            Err(reason) => {
                self.skipped += 1;
                self.details
                    .push(format!("  job {label}: skipped, {reason}"));
            }
        }
    }
}

impl Run<'_> {
    pub(super) fn cron(&mut self) -> io::Result<()> {
        let Some(jobs) = self.cron_jobs()? else {
            return Ok(());
        };
        let folder = self.to.join("cron");
        if !self.cron_folder(&folder)? {
            self.line(format!(
                "{JOBS}: skipped, cron in the Reformed home is not a folder"
            ));
            return Ok(());
        }
        let tally = self.write_cron_jobs(&jobs, &folder)?;
        self.report_cron(tally);
        Ok(())
    }

    /// The Hermes jobs, or `None` after reporting why there are none to convert.
    fn cron_jobs(&mut self) -> io::Result<Option<Vec<Value>>> {
        let from = self.from.join("cron").join("jobs.json");
        if !self.cron_source_is_file(&from) {
            return Ok(None);
        }
        let Some(bytes) = read_document(&from)? else {
            self.problem(format!("{JOBS}: larger than 64 MiB"));
            return Ok(None);
        };
        match cron::jobs(&bytes) {
            Ok(jobs) => Ok(Some(jobs)),
            Err(reason) => {
                self.problem(format!("{JOBS}: {reason}"));
                Ok(None)
            }
        }
    }

    fn cron_source_is_file(&mut self, from: &Path) -> bool {
        match source(from) {
            Source::Missing => self.line(format!("{JOBS}: not in the Hermes home")),
            Source::Dir | Source::Other => {
                self.line(format!("{JOBS}: skipped, not a regular file"));
            }
            Source::File => return true,
        }
        false
    }

    /// Whether the Reformed cron folder can hold the jobs, creating it when
    /// missing.
    fn cron_folder(&mut self, folder: &Path) -> io::Result<bool> {
        match fs::symlink_metadata(folder) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(writer) = self.writer.as_deref_mut() {
                    writer.mkdir(folder)?;
                }
                Ok(true)
            }
            Ok(meta) => Ok(meta.is_dir()),
            Err(_) => Ok(false),
        }
    }

    fn write_cron_jobs(&mut self, jobs: &[Value], folder: &Path) -> io::Result<Tally> {
        let now = jiff::Timestamp::now();
        let scripts = self.from.join("scripts");
        let mut ids = HashSet::new();
        let mut tally = Tally::default();
        for (position, job) in jobs.iter().enumerate() {
            let label = cron::label(job, position + 1);
            let outcome = match cron::convert(job, now, &scripts) {
                Err(reason) => Err(reason),
                Ok((job, note)) => self.write_cron_job(&job, folder, &mut ids)?.map(|()| note),
            };
            tally.record(&label, outcome);
        }
        Ok(tally)
    }

    /// Writes one converted job unless another has its id or its file exists.
    fn write_cron_job(
        &mut self,
        job: &CronJob,
        folder: &Path,
        ids: &mut HashSet<String>,
    ) -> io::Result<Result<(), String>> {
        let path = folder.join(format!("{}.json", job.id));
        if !ids.insert(job.id.to_ascii_lowercase()) {
            return Ok(Err("another job has the same id".into()));
        }
        if present(&path) {
            return Ok(Err("already in the Reformed home and left unchanged".into()));
        }
        if let Some(writer) = self.writer.as_deref_mut() {
            let bytes = serde_json::to_vec_pretty(job).map_err(io::Error::other)?;
            writer.write_new(&bytes, &path)?;
        }
        Ok(Ok(()))
    }

    fn report_cron(&mut self, tally: Tally) {
        let verb = if self.writer.is_some() {
            "written"
        } else {
            "to write"
        };
        self.line(format!(
            "{JOBS}: {} jobs {verb} paused, {} skipped",
            tally.written, tally.skipped
        ));
        self.report.lines.extend(tally.details);
        if tally.written > 0 {
            self.line("  Check each job, then start it with `reformed cron resume <id>`.".into());
        }
    }
}
