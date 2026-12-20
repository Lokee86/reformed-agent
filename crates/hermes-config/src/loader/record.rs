//! Publish a recovery marker without overwriting another window's turn.
use super::{
    atomic_temp_path, check_no_follow_leaf, create_temp_file, io_to_config_error,
    verify_no_follow_target, verify_parent_unchanged, ConfigError, NoFollowRead,
};
use std::io::Write;
use std::path::Path;

/// Publish a complete, private record only if the name is still free. A hard
/// link never replaces an existing leaf, including a concurrently created one.
/// Keep the file open to distinguish even a byte-identical replacement.
pub fn create_new_owner_only_text(
    path: &Path,
    content: String,
) -> Result<NoFollowRead, ConfigError> {
    let (parent, target) = verify_no_follow_target(path, None, false)?;
    let temp = atomic_temp_path(&target)?;
    let mut open = create_temp_file(&temp, &target, true).map_err(io_to_config_error)?;
    let result = (|| {
        open.write_all(content.as_bytes())
            .map_err(io_to_config_error)?;
        open.sync_all().map_err(io_to_config_error)?;
        let identity = crate::file_identity_from_file(&open)
            .ok_or_else(|| ConfigError::ParseError("Could not identify the new file".to_owned()))?;
        verify_parent_unchanged(path, &parent)?;
        check_no_follow_leaf(&temp, Some(identity), true)?;
        std::fs::hard_link(&temp, &target).map_err(io_to_config_error)?;
        Ok(NoFollowRead {
            content,
            identity,
            open,
        })
    })();
    let _ = std::fs::remove_file(&temp);
    if result.is_ok() {
        let _ = std::fs::File::open(parent).and_then(|dir| dir.sync_all());
    }
    result
}

impl NoFollowRead {
    /// Both reads must still refer to the same live file and the same text.
    pub fn same_record(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.content == other.content
            && crate::file_identity_from_file(&self.open) == Some(self.identity)
    }
}
