use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use hermes_core::AgentError;

use super::{KanbanStore, KANBAN_SCHEMA_VERSION, KANBAN_STATE_DIR};

const KANBAN_STORE_FILE: &str = "boards.json";

pub fn kanban_store_path() -> PathBuf {
    kanban_store_path_in(&hermes_config::hermes_home())
}

pub(crate) fn kanban_store_path_in(home: &Path) -> PathBuf {
    home.join(KANBAN_STATE_DIR).join(KANBAN_STORE_FILE)
}

pub fn load_store() -> Result<KanbanStore, AgentError> {
    lock_store()?.load()
}

/// Atomically replace a board snapshot. Read-modify-write commands hold one
/// lock across both operations instead.
pub fn save_store(store: &KanbanStore) -> Result<PathBuf, AgentError> {
    lock_store()?.save(store)
}

/// Keep the lock beside the JSON file so replacing the JSON preserves the lock.
pub(crate) struct KanbanStoreLock {
    path: PathBuf,
    file: File,
}

pub(crate) fn lock_store() -> Result<KanbanStoreLock, AgentError> {
    KanbanStoreLock::open(kanban_store_path())
}

fn io_err(op: &str, path: &Path, error: std::io::Error) -> AgentError {
    AgentError::Io(format!("{op} {} failed: {error}", path.display()))
}

impl KanbanStoreLock {
    pub(super) fn open(path: PathBuf) -> Result<Self, AgentError> {
        let lock_path = path.with_extension("lock");
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_err("create", parent, e))?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| io_err("open", &lock_path, e))?;
        file.lock().map_err(|e| io_err("lock", &lock_path, e))?;
        Ok(Self { path, file })
    }

    pub(crate) fn load(&self) -> Result<KanbanStore, AgentError> {
        load_store_from_path(&self.path)
    }

    pub(crate) fn save(self, store: &KanbanStore) -> Result<PathBuf, AgentError> {
        save_store_to_path(store, &self.path)
    }
}

impl Drop for KanbanStoreLock {
    fn drop(&mut self) {
        // A concurrent fork can temporarily keep the file description open.
        let _ = self.file.unlock();
    }
}

pub(super) fn load_store_from_path(path: &Path) -> Result<KanbanStore, AgentError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let store = KanbanStore::default();
            save_store_to_path(&store, path)?;
            return Ok(store);
        }
        Err(error) if error.kind() == ErrorKind::InvalidData => {
            return Err(corrupt_store_error(path, format!("read failed: {error}")));
        }
        Err(error) => {
            return Err(AgentError::Io(format!(
                "read {} failed: {error}",
                path.display()
            )));
        }
    };
    let mut store = serde_json::from_str::<KanbanStore>(&raw)
        .map_err(|e| corrupt_store_error(path, format!("parse failed: {e}")))?;
    if store.boards.is_empty() {
        return Err(corrupt_store_error(
            path,
            "store has no boards; refusing to auto-initialize over existing state",
        ));
    }
    normalize_store(&mut store);
    Ok(store)
}

pub(super) fn save_store_to_path(store: &KanbanStore, path: &Path) -> Result<PathBuf, AgentError> {
    let serialized = serde_json::to_vec_pretty(store)
        .map_err(|e| AgentError::Config(format!("serialize kanban store failed: {}", e)))?;
    hermes_config::loader::atomic_write_bytes(path, &serialized)
        .map_err(|e| AgentError::Io(format!("write {} failed: {}", path.display(), e)))?;
    Ok(path.to_path_buf())
}

fn normalize_store(store: &mut KanbanStore) {
    if store.schema_version == 0 {
        store.schema_version = KANBAN_SCHEMA_VERSION;
    }
    if !store
        .boards
        .iter()
        .any(|board| board.id == store.current_board_id)
    {
        store.current_board_id = store.boards[0].id.clone();
    }
}

fn corrupt_store_error(path: &Path, reason: impl AsRef<str>) -> AgentError {
    let backup = backup_corrupt_store(path);
    let backup_detail = backup
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "<backup failed>".to_string());
    AgentError::Config(format!(
        "Refusing to open corrupt kanban store at {}: {}. Original preserved; backup at {}.",
        path.display(),
        reason.as_ref(),
        backup_detail
    ))
}

fn backup_corrupt_store(path: &Path) -> Option<PathBuf> {
    let timestamp = jiff::Timestamp::now()
        .strftime("%Y%m%dT%H%M%SZ")
        .to_string();
    backup_corrupt_store_with_timestamp(path, &timestamp)
}

fn backup_corrupt_store_with_timestamp(path: &Path, timestamp: &str) -> Option<PathBuf> {
    let resolved = path.canonicalize().ok()?;
    let parent = resolved.parent()?.to_path_buf();
    let base_name = resolved.file_name()?.to_string_lossy();
    let base_backup_name = format!("{base_name}.corrupt.{timestamp}");
    for idx in 0..100 {
        let backup_name = if idx == 0 {
            base_backup_name.clone()
        } else {
            format!("{base_backup_name}.{idx}")
        };
        let candidate = parent.join(backup_name);
        if candidate.parent() != Some(parent.as_path()) || candidate.exists() {
            continue;
        }
        if std::fs::copy(&resolved, &candidate).is_ok() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn commit_unlocks_while_a_duplicate_descriptor_is_still_open() {
        let home = tempfile::tempdir().unwrap();
        let path = kanban_store_path_in(home.path());
        let lock = KanbanStoreLock::open(path.clone()).unwrap();
        let snapshot = lock.load().unwrap();
        let duplicate = lock.file.try_clone().unwrap();
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))
            .unwrap();
        assert!(matches!(
            contender.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));

        lock.save(&snapshot).unwrap();
        contender
            .try_lock()
            .expect("commit must unlock before the duplicate closes");
        contender.unlock().unwrap();
        drop(duplicate);
    }

    #[test]
    fn lock_open_and_backup_cover_edge_paths() {
        let dir = tempfile::tempdir().unwrap();
        // OpenOptions::open fails when lock_path is a directory.
        let blocked = dir.path().join("store.json");
        std::fs::create_dir(blocked.with_extension("lock")).unwrap();
        assert!(KanbanStoreLock::open(blocked).is_err());

        // Path with no parent fails open cleanly.
        assert!(KanbanStoreLock::open(PathBuf::from("")).is_err());

        // Backup on a corrupt file twice with a fixed timestamp deterministically exercises idx > 0 & continue.
        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, b"{").unwrap();
        let first = backup_corrupt_store_with_timestamp(&corrupt, "20260101T000000Z");
        let second = backup_corrupt_store_with_timestamp(&corrupt, "20260101T000000Z");
        assert_eq!(
            first
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str()),
            Some("corrupt.json.corrupt.20260101T000000Z")
        );
        assert_eq!(
            second
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str()),
            Some("corrupt.json.corrupt.20260101T000000Z.1")
        );

        // Backup on a directory cannot copy, exhausting all 100 attempts and returning None.
        let sub = dir.path().join("adir");
        std::fs::create_dir(&sub).unwrap();
        assert!(backup_corrupt_store(&sub).is_none());
    }
}
