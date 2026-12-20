//! Serialise profile edits across processes, including those using a symlink.
use super::{
    check_no_follow_leaf, create_profile_temp_file, editable_config, io_to_config_error,
    normalize_yaml_sequence_indent, open_regular_file_no_follow_as, read_regular_file_no_follow,
    resolve_credential_link_target, secure_config_file, target_parent,
    try_load_managed_config_overlay, user_config_ignored, validate_user_config_value,
    verify_no_follow_target, yaml_to_config_error, ConfigError, GatewayConfig, NoFollowRead,
};
use serde_yaml::Value;
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod edit;
mod model;

pub(super) use edit::check_provider_routes;
pub use edit::UserConfigEdit;

const LOCK_TIMEOUT: Duration = Duration::from_secs(15);

/// A rename replaces the YAML file, so lock its stable sibling instead. Never
/// unlink it on release: an existing waiter would hold the abandoned inode.
pub(super) struct Update<'a> {
    path: &'a Path,
    target: PathBuf,
    before: Option<NoFollowRead>,
    lock: File,
}

fn lock_path(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// Serialise updates to a store whose leaf is never a symlink. Hold the
/// returned file from before the read until after the atomic replacement.
/// Keep the sibling lock file in place so queued writers share one lock.
pub fn lock_for_update(target: &Path) -> Result<File, ConfigError> {
    fs::create_dir_all(target_parent(target)).map_err(io_to_config_error)?;
    lock_profile(target, LOCK_TIMEOUT)
}

fn lock_profile(target: &Path, timeout: Duration) -> Result<File, ConfigError> {
    let path = lock_path(target);
    if let Err(err) = create_profile_temp_file(&path, &path) {
        if err.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(io_to_config_error(err));
        }
    }
    // NFS emulates an exclusive `flock` with a lock that needs write access.
    let (file, identity) = open_regular_file_no_follow_as(&path, &path, true)?;
    if identity.links != 1 {
        return Err(ConfigError::ValidationError(
            "profile lock has multiple links".into(),
        ));
    }
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if start.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(lock_failed(err)),
        }
    }
    check_no_follow_leaf(&path, Some(identity), true)?;
    Ok(file)
}

fn lock_failed(err: TryLockError) -> ConfigError {
    match err {
        TryLockError::WouldBlock => {
            ConfigError::MergeConflict("timed out waiting for profile lock".into())
        }
        TryLockError::Error(err) => io_to_config_error(err),
    }
}

fn resolve_profile(path: &Path) -> Result<PathBuf, ConfigError> {
    let resolved = resolve_credential_link_target(path).map_err(io_to_config_error)?;
    let (_, target) = verify_no_follow_target(&resolved, None, false)?;
    Ok(target)
}

fn snapshot(target: &Path) -> Result<Option<NoFollowRead>, ConfigError> {
    if !target.try_exists().map_err(io_to_config_error)? {
        return Ok(None);
    }
    read_regular_file_no_follow(target).map(Some)
}

impl<'a> Update<'a> {
    pub(super) fn open(path: &'a Path) -> Result<(Self, Value), ConfigError> {
        fs::create_dir_all(target_parent(path)).map_err(io_to_config_error)?;
        let target = resolve_profile(path)?;
        let lock = lock_profile(&target, LOCK_TIMEOUT)?;
        let before = snapshot(&target)?;
        let text = before.as_ref().map_or("", |read| &read.content);
        let root = editable_config(path, text)?;
        Ok((
            Self {
                path,
                target,
                before,
                lock,
            },
            root,
        ))
    }

    pub(super) fn save(self, root: &Value, changed: bool) -> Result<(), ConfigError> {
        let (_, text) = encode(root, changed)?;
        self.replace(text.as_deref())
    }

    fn matches(&self, other: Option<&NoFollowRead>) -> bool {
        self.before.as_ref().map(|f| (f.identity, &f.content))
            == other.map(|f| (f.identity, &f.content))
    }

    pub(super) fn replace(self, yaml: Option<&str>) -> Result<(), ConfigError> {
        let conflict = || {
            ConfigError::MergeConflict(format!("{} changed during the update", self.path.display()))
        };
        let lock_id = crate::file_identity_from_file(&self.lock).ok_or_else(conflict)?;
        check_no_follow_leaf(&lock_path(&self.target), Some(lock_id), true)?;
        if resolve_profile(self.path)? != self.target {
            return Err(conflict());
        }
        // Also catch in-place edits from programs that do not take the lock.
        // The handle stays open until the atomic writer's final identity check.
        let current = snapshot(&self.target)?;
        if !self.matches(current.as_ref()) {
            return Err(conflict());
        }
        drop(current);
        let Some(yaml) = yaml else {
            return secure_config_file(&self.target);
        };
        let Some(read) = self.before else {
            return create_profile(&self.target, yaml.as_bytes());
        };
        replace_profile(&self.target, yaml.as_bytes(), read)
    }
}

// Set access on the staged file so a later replacement cannot be chmodded.
fn replace_profile(path: &Path, bytes: &[u8], read: NoFollowRead) -> Result<(), ConfigError> {
    super::atomic_write_bytes_with_mode(
        path,
        bytes,
        super::AtomicWriteMode::NoFollowExisting {
            identity: Some(read.identity),
            profile: Some(&read.content),
        },
        Some(read.open),
    )
}

// A non-cooperating writer may create the profile after the last snapshot.
// Publish only if the name is still free, with private access from creation.
fn create_profile(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    use std::io::Write;

    let parent = target_parent(path);
    let mut temp = tempfile::Builder::new()
        .prefix(".profile-")
        .make_in(parent, |tmp| create_profile_temp_file(tmp, path))
        .map_err(io_to_config_error)?;
    temp.write_all(bytes).map_err(io_to_config_error)?;
    temp.as_file().sync_all().map_err(io_to_config_error)?;
    super::verify_parent_unchanged(path, parent)?;
    temp.into_temp_path()
        .persist_noclobber(path)
        .map_err(|err| publish_failed(err.error))
}

fn publish_failed(err: std::io::Error) -> ConfigError {
    if err.kind() == std::io::ErrorKind::AlreadyExists {
        ConfigError::MergeConflict("another writer created the profile".into())
    } else {
        io_to_config_error(err)
    }
}

/// Save a global model selection without serialising the effective settings.
/// Return the validated user settings for diagnostics about this exact edit.
pub fn persist_model_selection(path: &Path, selection: &str) -> Result<GatewayConfig, ConfigError> {
    let managed = model_policy()?;
    let result = Update::open(path).and_then(|(update, root)| {
        save_selection(update, root, selection, managed.as_ref(), false)
    });
    // A gateway may keep a process default on a plain file error. That
    // fallback must never bypass a managed model or a changed policy.
    if matches!(result, Err(ConfigError::ParseError(_)))
        && (managed.as_ref().is_some_and(|m| m.get("model").is_some())
            || model_policy()? != managed)
    {
        return Err(ConfigError::ValidationError(
            "cannot verify the managed model after a profile error".into(),
        ));
    }
    result
}

fn save_selection(
    update: Update<'_>,
    mut root: Value,
    selection: &str,
    managed: Option<&serde_json::Value>,
    other_changes: bool,
) -> Result<GatewayConfig, ConfigError> {
    let provider = managed
        .and_then(|m| m.get("model"))
        .map(managed_provider)
        .transpose()?;
    let changed = model::select(&mut root, selection, provider)?;
    let (config, text) = encode(&root, changed || other_changes)?;
    if model_policy()?.as_ref() != managed {
        return Err(ConfigError::MergeConflict(
            "managed settings changed during the update".into(),
        ));
    }
    update.replace(text.as_deref())?;
    Ok(config)
}

fn encode(root: &Value, changed: bool) -> Result<(GatewayConfig, Option<String>), ConfigError> {
    let config = validate_user_config_value(root)?;
    let text = if changed {
        let yaml = serde_yaml::to_string(root).map_err(yaml_to_config_error)?;
        Some(normalize_yaml_sequence_indent(&yaml))
    } else {
        None
    };
    Ok((config, text))
}

fn model_policy() -> Result<Option<serde_json::Value>, ConfigError> {
    if user_config_ignored() {
        return Err(ConfigError::ValidationError(
            "the user profile is disabled".into(),
        ));
    }
    try_load_managed_config_overlay()
        .map(|managed| managed.map(|(settings, _)| settings))
        .map_err(|_| ConfigError::ValidationError("cannot read managed settings".into()))
}

fn managed_provider(model: &serde_json::Value) -> Result<&str, ConfigError> {
    model
        .as_str()
        .and_then(|s| s.strip_suffix(':'))
        .filter(|s| !s.is_empty() && !s.contains(':'))
        .ok_or_else(|| ConfigError::ValidationError("the default model is managed".into()))
}

#[cfg(test)]
mod edit_tests;
#[cfg(test)]
mod tests;
