//! Serialize [`RunRecord`](crate::result::RunRecord) to disk for CI artifacts and baselines.
//!
//! Parquet / historical diff (`hermes bench compare`) can build on the same JSON.

use std::fs;
use std::path::Path;

use crate::error::EvalError;
use crate::result::RunRecord;

/// Persists evaluation results (implementations may add compression or uploads).
pub trait Reporter: Send + Sync {
    fn write_run(&self, record: &RunRecord, path: &Path) -> Result<(), EvalError>;
}

/// Pretty JSON, one file per run (e.g. `evals/run-2026-04-17.json`).
#[derive(Debug, Default, Clone, Copy)]
pub struct JsonReporter;

impl Reporter for JsonReporter {
    fn write_run(&self, record: &RunRecord, path: &Path) -> Result<(), EvalError> {
        let bytes = serde_json::to_vec_pretty(record)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, bytes)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::BenchmarkMetadata;
    use crate::error::EvalError;
    use crate::result::AggregateMetrics;
    use jiff::Timestamp;

    #[test]
    fn json_reporter_writes_file_and_rejects_invalid_paths() {
        let output = tempfile::tempdir().unwrap();
        let path = output.path().join("reports").join("run.json");
        let record = RunRecord {
            run_id: "test".into(),
            benchmark: BenchmarkMetadata {
                id: "x".into(),
                name: "x".into(),
                source: "x".into(),
                version: "0".into(),
            },
            started_at: Timestamp::now(),
            finished_at: None,
            seed: 0,
            concurrency: 1,
            model: "m".into(),
            tasks: vec![],
            metrics: AggregateMetrics::default(),
        };
        JsonReporter.write_run(&record, &path).expect("write");
        let bytes = fs::read(&path).unwrap();
        let report: RunRecord = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(report.run_id, record.run_id);
        assert!(matches!(
            JsonReporter.write_run(&record, output.path()),
            Err(EvalError::Io(_))
        ));
        assert!(matches!(
            JsonReporter.write_run(&record, &path.join("next.json")),
            Err(EvalError::Io(_))
        ));
        assert!(matches!(
            JsonReporter.write_run(&record, Path::new("")),
            Err(EvalError::Io(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}
