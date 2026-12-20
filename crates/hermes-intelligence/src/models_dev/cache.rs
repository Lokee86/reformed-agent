//! Disk cache for the models.dev registry.
//!
//! Mirrors `_load_disk_cache` / `_save_disk_cache` in `agent/models_dev.py`
//! plus the `atomic_json_write` helper from `agent/utils.py`. Atomicity is
//! achieved by writing to a sibling temp file then renaming — the standard
//! POSIX `rename(2)` is atomic on the same filesystem, and the `tempfile`
//! crate's `NamedTempFile::persist` performs the rename.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tracing::debug;

/// Default disk cache path: `models_dev_cache.json` in
/// `hermes_config::hermes_home`.
pub fn default_cache_path() -> PathBuf {
    hermes_config::hermes_home().join("models_dev_cache.json")
}

/// Load a registry snapshot from disk; returns `None` on any failure.
///
/// "Failure" is broad on purpose to match the Python try/except that
/// silently returns `{}`: missing file, permission errors, malformed JSON,
/// I/O errors are all treated as "no cache available".
pub fn load(path: &Path) -> Option<Value> {
    if !path.exists() {
        return None;
    }
    match fs::read_to_string(path) {
        Ok(s) => match serde_json::from_str::<Value>(&s) {
            Ok(v) if v.is_object() => Some(v),
            Ok(_) => {
                debug!(?path, "models.dev disk cache is not an object; ignoring");
                None
            }
            Err(e) => {
                debug!(?path, "Failed to parse models.dev disk cache: {e}");
                None
            }
        },
        Err(e) => {
            debug!(?path, "Failed to read models.dev disk cache: {e}");
            None
        }
    }
}

/// Atomically save a registry snapshot to disk.
///
/// Steps:
/// 1. Create parent directory if missing.
/// 2. Write to a `tempfile::NamedTempFile` in the same directory.
/// 3. `persist()` (rename) over the destination.
///
/// On any error returns `Err`; callers may choose to log and continue.
pub fn save(path: &Path, data: &Value) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            fs::create_dir_all(parent)?;
            parent
        }
        _ => Path::new("."),
    };
    // Compact JSON, no separators trailing whitespace — matches Python's
    // `separators=(",", ":"), indent=None` for cache compactness.
    let bytes = serde_json::to_vec(data).map_err(std::io::Error::other)?;

    // Same parent dir so rename is on one filesystem and therefore atomic.
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&bytes)?;
    tmp.flush()?;
    tmp.persist(path).map_err(std::io::Error::other)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_cache_path_is_in_the_own_home_not_upstreams() {
        let tmp = tempfile::tempdir().unwrap();
        let keys = ["HOME", "HERMES_HOME", "REFORMED_AGENT_HOME"];
        let saved: Vec<_> = keys.iter().map(std::env::var_os).collect();
        std::env::set_var("HOME", tmp.path());
        std::env::remove_var("HERMES_HOME");
        std::env::remove_var("REFORMED_AGENT_HOME");
        let path = default_cache_path();
        for (key, value) in keys.iter().zip(saved) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        assert_eq!(
            path,
            tmp.path()
                .join(".reformed-agent")
                .join("models_dev_cache.json")
        );
    }

    #[test]
    fn save_then_load_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json");
        let data = json!({
            "anthropic": {
                "name": "Anthropic",
                "models": {"claude-sonnet-4-5": {"limit": {"context": 200000}}}
            }
        });
        save(&path, &data).unwrap();
        let loaded = load(&path).expect("cache should load");
        assert_eq!(loaded, data);
    }

    #[test]
    fn load_missing_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope.json");
        assert!(load(&path).is_none());
    }

    #[test]
    fn load_invalid_json_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.json");
        std::fs::write(&path, b"not json{{{").unwrap();
        assert!(load(&path).is_none());
    }

    #[test]
    fn load_non_object_json_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("array.json");
        std::fs::write(&path, b"[1, 2, 3]").unwrap();
        assert!(load(&path).is_none());
    }

    #[test]
    fn load_directory_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).is_none());
    }

    #[test]
    fn save_creates_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/sub/dir/cache.json");
        let data = json!({"k": "v"});
        save(&path, &data).unwrap();
        assert!(path.exists());
        let loaded = load(&path).unwrap();
        assert_eq!(loaded, data);
    }

    #[test]
    fn save_rejects_empty_path_without_parent() {
        assert!(save(Path::new(""), &json!({"k": "v"})).is_err());
    }
}
