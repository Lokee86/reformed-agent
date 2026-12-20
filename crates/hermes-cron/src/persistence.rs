//! Job persistence layer for the cron scheduler.
//!
//! Provides a trait for persisting cron jobs and a file-based implementation
//! that stores jobs as JSON files in `~/.hermes/cron/`.

use std::path::PathBuf;
use std::{collections::HashSet, ffi::OsStr};

use async_trait::async_trait;
use tokio::fs;

use crate::job::CronJob;

// ---------------------------------------------------------------------------
// JobPersistence trait
// ---------------------------------------------------------------------------

/// Trait for persisting cron job state.
#[async_trait]
pub trait JobPersistence: Send + Sync {
    /// Stable sibling locks for independent schedulers sharing this store.
    /// Purely in-memory implementations only need the scheduler's own mutex.
    fn coordination_dir(&self) -> Option<PathBuf> {
        None
    }

    /// Save all jobs (bulk replace).
    async fn save_jobs(&self, jobs: &[CronJob]) -> Result<(), CronPersistenceError>;

    /// Load all persisted jobs.
    async fn load_jobs(&self) -> Result<Vec<CronJob>, CronPersistenceError>;

    /// Save or update a single job.
    async fn save_job(&self, job: &CronJob) -> Result<(), CronPersistenceError>;

    /// Delete a single job by ID.
    async fn delete_job(&self, id: &str) -> Result<(), CronPersistenceError>;
}

// ---------------------------------------------------------------------------
// CronPersistenceError
// ---------------------------------------------------------------------------

/// Errors that can occur during persistence operations.
#[derive(Debug, thiserror::Error)]
pub enum CronPersistenceError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("Corrupted persistence data: {0}")]
    Corrupted(String),

    #[error("SQLite error: {0}")]
    Sqlite(String),
}

impl From<rusqlite::Error> for CronPersistenceError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e.to_string())
    }
}

// ---------------------------------------------------------------------------
// FileJobPersistence
// ---------------------------------------------------------------------------

/// File-based job persistence. Stores each job as a JSON file in `data_dir`.
///
/// Directory structure:
/// ```text
/// data_dir/
///   <job-id>.json
///   <job-id>.json
/// ```
#[derive(Debug, Clone)]
pub struct FileJobPersistence {
    data_dir: PathBuf,
}

impl FileJobPersistence {
    /// Create a new file persistence instance using the default data directory.
    ///
    /// The default location is determined by the `directories` crate:
    /// - macOS: `~/Library/Application Support/hermes/cron/`
    /// - Linux: `~/.local/share/hermes/cron/`
    /// - Windows: `C:\Users\{User}\AppData\Roaming\hermes\cron\`
    pub fn new() -> Self {
        Self {
            data_dir: default_data_dir(),
        }
    }

    /// Create a file persistence instance with a custom data directory.
    pub fn with_dir(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    /// Return the data directory path.
    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    /// Ensure the data directory exists.
    async fn ensure_dir(&self) -> Result<(), std::io::Error> {
        fs::create_dir_all(&self.data_dir).await?;
        secure_dir(&self.data_dir).await
    }

    /// Return the file path for a given job ID.
    fn job_path(&self, id: &str) -> PathBuf {
        self.data_dir.join(format!("{}.json", id))
    }

    /// Atomically write a job file by writing to a temporary file and renaming.
    ///
    /// A symlinked job file keeps its link: the temporary file is staged
    /// beside the link's target and renamed over the target.
    async fn atomic_write_job(&self, id: &str, contents: &str) -> Result<(), std::io::Error> {
        let dst = hermes_config::resolve_symlink_target(&self.job_path(id));
        // A dangling link can name a folder that does not exist yet.
        let parent = dst.parent().unwrap_or(&self.data_dir);
        fs::create_dir_all(parent).await?;
        let tmp = dst.with_file_name(format!(".{}.{}.tmp", id, uuid::Uuid::new_v4()));
        fs::write(&tmp, contents).await?;
        secure_file(&tmp).await?;
        fs::rename(&tmp, &dst).await?;
        secure_file(&dst).await?;
        Ok(())
    }
}

#[cfg(unix)]
async fn secure_dir(path: &std::path::Path) -> Result<(), std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    if fs::try_exists(path).await.unwrap_or(false) {
        fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).await?;
    }
    Ok(())
}

#[cfg(not(unix))]
async fn secure_dir(_path: &std::path::Path) -> Result<(), std::io::Error> {
    Ok(())
}

#[cfg(unix)]
async fn secure_file(path: &std::path::Path) -> Result<(), std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    if fs::try_exists(path).await.unwrap_or(false) {
        fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
    }
    Ok(())
}

#[cfg(not(unix))]
async fn secure_file(_path: &std::path::Path) -> Result<(), std::io::Error> {
    Ok(())
}

impl Default for FileJobPersistence {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl JobPersistence for FileJobPersistence {
    fn coordination_dir(&self) -> Option<PathBuf> {
        Some(self.data_dir.join(".scheduler"))
    }

    async fn save_jobs(&self, jobs: &[CronJob]) -> Result<(), CronPersistenceError> {
        self.ensure_dir().await?;

        // Bulk save is treated as a replace operation:
        // 1) atomically write each desired job
        // 2) remove stale JSON files no longer present in `jobs`
        for job in jobs {
            check_job_name(&job.id)?;
        }
        let mut keep_ids = HashSet::new();
        for job in jobs {
            let contents = serde_json::to_string_pretty(job)?;
            self.atomic_write_job(&job.id, &contents).await?;
            keep_ids.insert(job.id.clone());
        }

        let mut entries = fs::read_dir(&self.data_dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension() != Some(OsStr::new("json")) {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !stem.eq_ignore_ascii_case("suggestions") && !keep_ids.contains(stem) {
                fs::remove_file(path).await?;
            }
        }
        Ok(())
    }

    async fn load_jobs(&self) -> Result<Vec<CronJob>, CronPersistenceError> {
        self.ensure_dir().await?;
        let mut jobs = Vec::new();

        let mut entries = fs::read_dir(&self.data_dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path
                .file_stem()
                .and_then(OsStr::to_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("suggestions"))
            {
                continue;
            }
            if path.extension().is_some_and(|ext| ext == "json") {
                let contents = fs::read_to_string(&path).await?;
                let job = serde_json::from_str::<CronJob>(&contents).map_err(|e| {
                    CronPersistenceError::Corrupted(format!(
                        "failed to parse job file {}: {}",
                        path.display(),
                        e
                    ))
                })?;
                jobs.push(job);
            }
        }

        Ok(jobs)
    }

    async fn save_job(&self, job: &CronJob) -> Result<(), CronPersistenceError> {
        check_job_name(&job.id)?;
        self.ensure_dir().await?;
        let contents = serde_json::to_string_pretty(job)?;
        self.atomic_write_job(&job.id, &contents).await?;
        Ok(())
    }

    async fn delete_job(&self, id: &str) -> Result<(), CronPersistenceError> {
        check_job_name(id)?;
        let path = self.job_path(id);
        if fs::try_exists(&path).await.unwrap_or(false) {
            fs::remove_file(path).await?;
        }
        Ok(())
    }
}

fn check_job_name(id: &str) -> Result<(), CronPersistenceError> {
    if id.eq_ignore_ascii_case("suggestions") {
        return Err(CronPersistenceError::Corrupted(
            "reserved catalogue filename".into(),
        ));
    }
    Ok(())
}

/// Return the user's data directory for Hermes.
///
/// On macOS: ~/Library/Application Support/hermes
/// On Linux: ~/.local/share/hermes
/// On Windows: C:\Users\{User}\AppData\Roaming\hermes
fn default_data_dir() -> PathBuf {
    directories::ProjectDirs::from("", "hermes", "hermes")
        .map(|p| p.data_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
        .join("cron")
}

// ---------------------------------------------------------------------------
// SqliteJobPersistence
// ---------------------------------------------------------------------------

/// SQLite-based job persistence. Stores all jobs in a single `cron_jobs` table.
///
/// This is more robust than file-based persistence for concurrent access
/// and provides atomic operations.
#[derive(Debug)]
pub struct SqliteJobPersistence {
    db_path: PathBuf,
}

impl SqliteJobPersistence {
    /// Create a new SQLite persistence instance using the default data directory.
    pub fn new() -> Self {
        let dir = default_data_dir();
        Self {
            db_path: dir.join("cron_jobs.db"),
        }
    }

    /// Create a SQLite persistence instance with a custom database path.
    pub fn with_path(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    /// Open a connection and ensure the schema exists.
    fn open_connection(&self) -> Result<rusqlite::Connection, CronPersistenceError> {
        // Ensure parent directory exists
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent).map_err(CronPersistenceError::Io)?;
        }

        let conn = rusqlite::Connection::open(&self.db_path)?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS cron_jobs (
                id TEXT PRIMARY KEY,
                data TEXT NOT NULL
            );",
        )?;

        Ok(conn)
    }
}

impl Default for SqliteJobPersistence {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl JobPersistence for SqliteJobPersistence {
    fn coordination_dir(&self) -> Option<PathBuf> {
        let mut dir = self.db_path.clone();
        dir.add_extension("scheduler");
        Some(dir)
    }

    async fn save_jobs(&self, jobs: &[CronJob]) -> Result<(), CronPersistenceError> {
        let conn = self.open_connection()?;

        let tx = conn.unchecked_transaction()?;

        // Clear existing and re-insert all
        tx.execute("DELETE FROM cron_jobs", [])?;

        for job in jobs {
            let data = serde_json::to_string(job)?;
            tx.execute(
                "INSERT INTO cron_jobs (id, data) VALUES (?1, ?2)",
                rusqlite::params![job.id, data],
            )?;
        }

        tx.commit()?;

        Ok(())
    }

    async fn load_jobs(&self) -> Result<Vec<CronJob>, CronPersistenceError> {
        let conn = self.open_connection()?;

        let mut stmt = conn.prepare("SELECT data FROM cron_jobs")?;

        let mut rows = stmt.query([])?;
        let mut jobs = Vec::new();
        while let Some(row) = rows.next()? {
            let data: String = row.get(0)?;
            let job = serde_json::from_str::<CronJob>(&data).map_err(|e| {
                CronPersistenceError::Corrupted(format!("failed to parse sqlite cron job row: {e}"))
            })?;
            jobs.push(job);
        }

        Ok(jobs)
    }

    async fn save_job(&self, job: &CronJob) -> Result<(), CronPersistenceError> {
        let conn = self.open_connection()?;
        let data = serde_json::to_string(job)?;

        conn.execute(
            "INSERT OR REPLACE INTO cron_jobs (id, data) VALUES (?1, ?2)",
            rusqlite::params![job.id, data],
        )?;

        Ok(())
    }

    async fn delete_job(&self, id: &str) -> Result<(), CronPersistenceError> {
        let conn = self.open_connection()?;

        conn.execute("DELETE FROM cron_jobs WHERE id = ?1", rusqlite::params![id])?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn persistence_defaults_use_the_same_cron_directory() {
        let files = FileJobPersistence::default();
        let sqlite = SqliteJobPersistence::default();

        assert_eq!(files.data_dir().file_name(), Some(OsStr::new("cron")));
        assert_eq!(sqlite.db_path, files.data_dir().join("cron_jobs.db"));
    }

    #[tokio::test]
    async fn both_backends_report_a_parent_file_without_replacing_it() {
        let dir = tempdir().unwrap();
        let parent = dir.path().join("cron");
        std::fs::write(&parent, b"existing file").unwrap();
        let files = FileJobPersistence::with_dir(parent.clone());
        let sqlite = SqliteJobPersistence::with_path(parent.join("cron_jobs.db"));

        assert!(matches!(
            files.load_jobs().await,
            Err(CronPersistenceError::Io(_))
        ));
        assert!(matches!(
            sqlite.load_jobs().await,
            Err(CronPersistenceError::Io(_))
        ));
        assert_eq!(std::fs::read(parent).unwrap(), b"existing file");
    }

    #[tokio::test]
    async fn test_save_and_load_job() {
        let dir = tempdir().unwrap();
        let persistence = FileJobPersistence::with_dir(dir.path().to_path_buf());

        let job = crate::job::CronJob::new("0 9 * * *", "Test job");
        persistence.save_job(&job).await.unwrap();

        let loaded = persistence.load_jobs().await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, job.id);
        assert_eq!(loaded[0].prompt, "Test job");
    }

    #[tokio::test]
    async fn test_delete_job() {
        let dir = tempdir().unwrap();
        let persistence = FileJobPersistence::with_dir(dir.path().to_path_buf());

        let job = crate::job::CronJob::new("0 9 * * *", "Test job");
        persistence.save_job(&job).await.unwrap();
        persistence.delete_job(&job.id).await.unwrap();

        let loaded = persistence.load_jobs().await.unwrap();
        assert!(loaded.is_empty());
    }

    #[tokio::test]
    async fn test_save_jobs_bulk() {
        let dir = tempdir().unwrap();
        let persistence = FileJobPersistence::with_dir(dir.path().to_path_buf());

        let job1 = crate::job::CronJob::new("0 9 * * *", "Job 1");
        let job2 = crate::job::CronJob::new("0 10 * * *", "Job 2");
        persistence
            .save_jobs(&[job1.clone(), job2.clone()])
            .await
            .unwrap();

        let loaded = persistence.load_jobs().await.unwrap();
        assert_eq!(loaded.len(), 2);
    }

    #[tokio::test]
    async fn test_save_jobs_bulk_removes_stale_entries() {
        let dir = tempdir().unwrap();
        let persistence = FileJobPersistence::with_dir(dir.path().to_path_buf());

        let job1 = crate::job::CronJob::new("0 9 * * *", "Job 1");
        let job2 = crate::job::CronJob::new("0 10 * * *", "Job 2");
        persistence
            .save_jobs(&[job1.clone(), job2.clone()])
            .await
            .unwrap();

        // Bulk replace with only one job should remove stale json files.
        persistence
            .save_jobs(std::slice::from_ref(&job1))
            .await
            .unwrap();

        let loaded = persistence.load_jobs().await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, job1.id);
    }

    #[tokio::test]
    async fn test_save_job_atomic_write_no_temp_files_left() {
        let dir = tempdir().unwrap();
        let persistence = FileJobPersistence::with_dir(dir.path().to_path_buf());
        let job = crate::job::CronJob::new("0 9 * * *", "Atomic write");
        persistence.save_job(&job).await.unwrap();

        let mut entries = fs::read_dir(dir.path()).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(!name.ends_with(".tmp"), "unexpected temp file: {name}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_job_through_a_symlink_updates_the_target_and_keeps_the_link() {
        let dir = tempdir().unwrap();
        let cron_dir = dir.path().join("cron");
        let real_dir = dir.path().join("dotfiles");
        std::fs::create_dir_all(&cron_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let persistence = FileJobPersistence::with_dir(cron_dir.clone());
        let job = crate::job::CronJob::new("0 9 * * *", "Linked job");
        let real = real_dir.join("job.json");
        std::fs::write(&real, "{}").unwrap();
        let link = persistence.job_path(&job.id);
        std::os::unix::fs::symlink(&real, &link).unwrap();

        persistence.save_job(&job).await.unwrap();

        assert!(link.is_symlink(), "the link was replaced by a regular file");
        assert!(std::fs::read_to_string(&real).unwrap().contains(&job.id));
        for folder in [&cron_dir, &real_dir] {
            for entry in std::fs::read_dir(folder).unwrap() {
                let name = entry.unwrap().file_name();
                let name = name.to_string_lossy();
                assert!(!name.ends_with(".tmp"), "unexpected temp file: {name}");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_job_through_a_dangling_symlink_creates_the_target() {
        let dir = tempdir().unwrap();
        let cron_dir = dir.path().join("cron");
        std::fs::create_dir_all(&cron_dir).unwrap();
        let persistence = FileJobPersistence::with_dir(cron_dir);
        let job = crate::job::CronJob::new("0 9 * * *", "Linked job");
        // Neither the target nor its folder exists yet.
        let real = dir.path().join("dotfiles").join("job.json");
        let link = persistence.job_path(&job.id);
        std::os::unix::fs::symlink(&real, &link).unwrap();

        persistence.save_job(&job).await.unwrap();

        assert!(link.is_symlink(), "the link was replaced by a regular file");
        assert!(std::fs::read_to_string(&real).unwrap().contains(&job.id));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_file_persistence_hardens_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let cron_dir = dir.path().join("cron");
        let persistence = FileJobPersistence::with_dir(cron_dir.clone());
        let job = crate::job::CronJob::new("0 9 * * *", "Private job");
        persistence.save_job(&job).await.unwrap();

        let dir_mode = std::fs::metadata(&cron_dir).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(persistence.job_path(&job.id))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    #[tokio::test]
    async fn test_file_load_jobs_fails_on_corrupt_json() {
        let dir = tempdir().unwrap();
        let persistence = FileJobPersistence::with_dir(dir.path().to_path_buf());

        let corrupt_path = dir.path().join("corrupt.json");
        fs::write(&corrupt_path, "{not-valid-json").await.unwrap();

        let err = persistence
            .load_jobs()
            .await
            .expect_err("must fail on corruption");
        assert!(
            matches!(err, CronPersistenceError::Corrupted(ref msg) if msg.contains("corrupt.json")),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn test_delete_nonexistent() {
        let dir = tempdir().unwrap();
        let persistence = FileJobPersistence::with_dir(dir.path().to_path_buf());
        // Deleting a nonexistent job should not error
        persistence.delete_job("nonexistent-id").await.unwrap();
    }

    // --- SQLite persistence tests ---

    #[tokio::test]
    async fn test_sqlite_save_and_load_job() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_cron.db");
        let persistence = SqliteJobPersistence::with_path(db_path);

        let job = crate::job::CronJob::new("0 9 * * *", "SQLite test job");
        persistence.save_job(&job).await.unwrap();

        let loaded = persistence.load_jobs().await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, job.id);
        assert_eq!(loaded[0].prompt, "SQLite test job");
    }

    #[tokio::test]
    async fn test_sqlite_delete_job() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_cron.db");
        let persistence = SqliteJobPersistence::with_path(db_path);

        let job = crate::job::CronJob::new("0 9 * * *", "Delete me");
        persistence.save_job(&job).await.unwrap();
        persistence.delete_job(&job.id).await.unwrap();

        let loaded = persistence.load_jobs().await.unwrap();
        assert!(loaded.is_empty());
    }

    #[tokio::test]
    async fn test_sqlite_save_jobs_bulk() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_cron.db");
        let persistence = SqliteJobPersistence::with_path(db_path);

        let job1 = crate::job::CronJob::new("0 9 * * *", "Job 1");
        let job2 = crate::job::CronJob::new("0 10 * * *", "Job 2");
        persistence.save_jobs(&[job1, job2]).await.unwrap();

        let loaded = persistence.load_jobs().await.unwrap();
        assert_eq!(loaded.len(), 2);
    }

    #[tokio::test]
    async fn sqlite_bulk_replacement_rolls_back_when_job_ids_collide() {
        let dir = tempdir().unwrap();
        let persistence = SqliteJobPersistence::with_path(dir.path().join("fixture.db"));
        let old = CronJob::new("0 9 * * *", "Review the existing draft");
        persistence.save_job(&old).await.unwrap();
        let first = CronJob::new("0 10 * * *", "Review the new draft");
        let mut duplicate = CronJob::new("0 11 * * *", "Review the duplicate draft");
        duplicate.id = first.id.clone();

        let result = persistence.save_jobs(&[first, duplicate]).await;
        assert!(matches!(
            result,
            Err(CronPersistenceError::Sqlite(message)) if message.contains("cron_jobs.id")
        ));
        let stored = persistence.load_jobs().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, old.id);
        assert_eq!(stored[0].prompt, old.prompt);
    }

    #[tokio::test]
    async fn sqlite_reports_unavailable_database_paths_without_changing_them() {
        let dir = tempdir().unwrap();
        let database = dir.path().join("fixture.db");
        std::fs::create_dir(&database).unwrap();
        let existing = database.join("note.txt");
        std::fs::write(&existing, "Existing fixture").unwrap();
        let persistence = SqliteJobPersistence::with_path(database);

        assert!(matches!(
            persistence.load_jobs().await,
            Err(CronPersistenceError::Sqlite(_))
        ));
        assert_eq!(
            std::fs::read_to_string(existing).unwrap(),
            "Existing fixture"
        );
    }

    #[tokio::test]
    async fn sqlite_rejects_an_incompatible_schema_and_preserves_existing_jobs() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("jobs.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE cron_jobs (id TEXT PRIMARY KEY);
             INSERT INTO cron_jobs VALUES ('existing-job');",
        )
        .unwrap();
        let persistence = SqliteJobPersistence::with_path(db_path);
        let new_job = CronJob::new("0 9 * * *", "Review the weekly draft");

        assert!(matches!(
            persistence.load_jobs().await,
            Err(CronPersistenceError::Sqlite(message)) if message.contains("no such column")
        ));
        assert!(matches!(
            persistence.save_job(&new_job).await,
            Err(CronPersistenceError::Sqlite(message)) if message.contains("no column named data")
        ));
        assert!(matches!(
            persistence.save_jobs(&[new_job]).await,
            Err(CronPersistenceError::Sqlite(message)) if message.contains("no column named data")
        ));
        let remaining = conn
            .prepare("SELECT id FROM cron_jobs")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<String>, _>>()
            .unwrap();
        assert_eq!(remaining, ["existing-job"]);
    }

    #[tokio::test]
    async fn test_sqlite_upsert() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_cron.db");
        let persistence = SqliteJobPersistence::with_path(db_path);

        let mut job = crate::job::CronJob::new("0 9 * * *", "Original");
        persistence.save_job(&job).await.unwrap();

        job.prompt = "Updated".to_string();
        persistence.save_job(&job).await.unwrap();

        let loaded = persistence.load_jobs().await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].prompt, "Updated");
    }

    #[tokio::test]
    async fn sqlite_rejects_invalid_json_and_binary_rows_then_loads_a_repaired_job() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_cron.db");
        let persistence = SqliteJobPersistence::with_path(db_path);
        let job = CronJob::new("0 9 * * *", "Read the local report");

        let conn = persistence.open_connection().unwrap();
        conn.execute(
            "INSERT INTO cron_jobs (id, data) VALUES (?1, ?2)",
            rusqlite::params![job.id, "{not-valid-json"],
        )
        .unwrap();

        let err = persistence
            .load_jobs()
            .await
            .expect_err("must fail on corruption");
        assert!(
            matches!(err, CronPersistenceError::Corrupted(ref msg) if msg.contains("sqlite cron job row")),
            "unexpected error: {err}"
        );

        conn.execute(
            "UPDATE cron_jobs SET data = ?1 WHERE id = ?2",
            rusqlite::params![b"{binary}".as_slice(), job.id],
        )
        .unwrap();
        assert!(matches!(
            persistence.load_jobs().await,
            Err(CronPersistenceError::Sqlite(message)) if message.contains("Invalid column type Blob")
        ));

        persistence.save_job(&job).await.unwrap();
        assert_eq!(persistence.load_jobs().await.unwrap(), [job]);
    }

    #[tokio::test]
    async fn test_sqlite_delete_nonexistent() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_cron.db");
        let persistence = SqliteJobPersistence::with_path(db_path);
        // Should not error
        persistence.delete_job("nonexistent-id").await.unwrap();
    }

    #[tokio::test]
    async fn sqlite_reports_non_database_file_and_root_path_without_parent() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("cron_jobs.db");
        let contents = b"not a database\n".repeat(300);
        tokio::fs::write(&db_path, &contents).await.unwrap();
        let persistence = SqliteJobPersistence::with_path(db_path.clone());

        assert!(matches!(
            persistence.load_jobs().await,
            Err(CronPersistenceError::Sqlite(message)) if message.contains("not a database")
        ));
        assert_eq!(tokio::fs::read(&db_path).await.unwrap(), contents);

        let root_persistence = SqliteJobPersistence::with_path(PathBuf::from("/"));
        assert!(matches!(
            root_persistence.load_jobs().await,
            Err(CronPersistenceError::Sqlite(_))
        ));
    }

    #[tokio::test]
    async fn secure_helpers_ignore_missing_paths() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing-entry");
        secure_dir(&missing).await.unwrap();
        secure_file(&missing).await.unwrap();
    }
}
