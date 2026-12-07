use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const DEFAULT_HOME_DIR: &str = ".reformed-agent";
/// Same rule as `hermes_config::hermes_home`: upstream's `~/.hermes` is never
/// chosen implicitly.
pub(crate) fn default_hermes_home() -> PathBuf {
    if let Some(home) = env_var_path("HERMES_HOME") {
        return home;
    }
    if let Some(home) = env_var_path("REFORMED_AGENT_HOME") {
        return home;
    }
    user_home_dir().join(DEFAULT_HOME_DIR)
}

fn env_var_path(var: &str) -> Option<PathBuf> {
    std::env::var(var)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn user_home_dir() -> PathBuf {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|home| !home.is_empty())
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

pub(crate) fn read_json_object(path: &Path) -> Map<String, Value> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Map::new();
    };
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

pub(crate) fn json_file_has_nonempty_string(path: &Path, keys: &[&str]) -> bool {
    let object = read_json_object(path);
    keys.iter().any(|key| {
        object
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    })
}

pub(crate) fn merge_and_write_owner_only(path: &Path, values: &Value) -> Result<(), String> {
    let incoming = values
        .as_object()
        .ok_or_else(|| "config must be a JSON object".to_string())?;
    let mut existing = read_json_object(path);
    merge_object_values(&mut existing, incoming);
    write_owner_only_atomic(path, &Value::Object(existing))
}

fn merge_object_values(existing: &mut Map<String, Value>, incoming: &Map<String, Value>) {
    for (key, value) in incoming {
        match (existing.get_mut(key), value) {
            (Some(Value::Object(existing_child)), Value::Object(incoming_child)) => {
                merge_object_values(existing_child, incoming_child);
            }
            _ => {
                existing.insert(key.clone(), value.clone());
            }
        }
    }
}

pub(crate) fn write_owner_only_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let mut raw = serde_json::to_vec_pretty(value).map_err(|e| format!("serialize config: {e}"))?;
    raw.push(b'\n');
    hermes_config::atomic_write_owner_only(path, &raw).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct EnvGuard {
        key: &'static str,
        previous: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var(key).ok();
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn owner_only_atomic_write_creates_private_json() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("secret.json");

        write_owner_only_atomic(&path, &json!({"api_key": "secret"})).expect("write config");

        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(parsed["api_key"], "secret");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn owner_only_atomic_write_keeps_a_symlinked_config() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let real = tmp.path().join("dotfiles").join("honcho.json");
        fs::create_dir_all(real.parent().expect("parent")).expect("dotfiles dir");
        fs::write(&real, "{}").expect("seed");
        let link = tmp.path().join("honcho.json");
        std::os::unix::fs::symlink(&real, &link).expect("link");

        write_owner_only_atomic(&link, &json!({"api_key": "new"})).expect("write config");

        assert!(link.is_symlink(), "the config link was replaced");
        assert!(fs::read_to_string(&real).expect("read").contains("new"));
        let mode = fs::metadata(&real).expect("metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn owner_only_atomic_write_refuses_a_link_whose_target_folder_is_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // As a link into a file system that is not mounted leaves it.
        let missing = tmp.path().join("unmounted");
        let link = tmp.path().join("honcho.json");
        std::os::unix::fs::symlink(missing.join("honcho.json"), &link).expect("link");

        assert!(write_owner_only_atomic(&link, &json!({"api_key": "new"})).is_err());
        assert!(!missing.exists(), "the link's target folder was created");
    }

    #[test]
    fn default_home_matches_ultra_home_precedence() {
        let _guard = TEST_ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let _home = EnvGuard::remove("HERMES_HOME");
        let _ultra = EnvGuard::remove("REFORMED_AGENT_HOME");
        let _userprofile = EnvGuard::remove("USERPROFILE");
        let _home_dir = EnvGuard::set("HOME", tmp.path());

        assert_eq!(default_hermes_home(), tmp.path().join(DEFAULT_HOME_DIR));

        let ultra_override = tmp.path().join("custom-ultra-home");
        let _ultra = EnvGuard::set("REFORMED_AGENT_HOME", &ultra_override);
        assert_eq!(default_hermes_home(), ultra_override);
    }

    #[test]
    fn default_home_never_adopts_upstream_hermes_home() {
        let _guard = TEST_ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let _home = EnvGuard::remove("HERMES_HOME");
        let _ultra = EnvGuard::remove("REFORMED_AGENT_HOME");
        let _userprofile = EnvGuard::remove("USERPROFILE");
        let _home_dir = EnvGuard::set("HOME", tmp.path());
        std::fs::create_dir_all(tmp.path().join(".hermes")).expect("upstream home");

        assert_eq!(default_hermes_home(), tmp.path().join(DEFAULT_HOME_DIR));
    }

    /// The plugins must read their configs from the home the file tools'
    /// write rule protects and `hermes memory setup` writes.
    #[test]
    fn the_runtime_memory_home_is_the_configured_hermes_home() {
        let _guard = TEST_ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let _home = EnvGuard::remove("HERMES_HOME");
        let _ultra = EnvGuard::remove("REFORMED_AGENT_HOME");
        let _userprofile = EnvGuard::set("USERPROFILE", tmp.path());
        let expected = tmp.path().join(DEFAULT_HOME_DIR);

        // Windows launched from a shell that sets no HOME.
        let _home_dir = EnvGuard::remove("HOME");
        assert_eq!(hermes_config::hermes_home(), expected);
        assert_eq!(PathBuf::from(crate::default_memory_home()), expected);

        let _home_dir = EnvGuard::set("HOME", "");
        assert_eq!(PathBuf::from(crate::default_memory_home()), expected);

        let padded = tmp.path().join("profile");
        let _home = EnvGuard::set("HERMES_HOME", format!("  {}  ", padded.display()));
        assert_eq!(hermes_config::hermes_home(), padded);
        assert_eq!(PathBuf::from(crate::default_memory_home()), padded);
    }
}
