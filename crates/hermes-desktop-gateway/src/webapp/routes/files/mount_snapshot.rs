//! The mount table the alias and overlay checks read, and those checks where no mount table is
//! read: off Linux they find nothing.

use std::path::Path;

use super::roots::RefusedEntry;

#[cfg(target_os = "linux")]
pub(crate) type MountSnapshot = Option<Vec<super::git_mount::MountInfo>>;
#[cfg(not(target_os = "linux"))]
pub(crate) struct MountSnapshot;

/// The mount table, read only when something is refused. `None` when it cannot be read, which
/// the checks below treat as an alias or overlay.
pub(crate) fn load_mount_snapshot(refused: &[RefusedEntry]) -> MountSnapshot {
    #[cfg(target_os = "linux")]
    {
        (!refused.is_empty())
            .then(super::git_mount::read_self_mountinfo)
            .flatten()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = refused;
        MountSnapshot
    }
}

pub(crate) fn path_overlaps_refused_mount(
    path: &Path,
    is_dir: bool,
    refused: &[RefusedEntry],
    mounts: &MountSnapshot,
) -> bool {
    #[cfg(target_os = "linux")]
    {
        super::git_mount::mount_overlaps_refused(path, is_dir, refused, mounts.as_deref())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, is_dir, refused, mounts);
        false
    }
}

/// Whether an overlay mount covers, or lies beneath, one of `paths` or a refused folder: see
/// `git_mount::overlay_in_play`. Checked before any byte under `paths` is read.
pub(crate) fn overlay_touches(
    paths: &[&Path],
    refused: &[RefusedEntry],
    mounts: &MountSnapshot,
) -> bool {
    #[cfg(target_os = "linux")]
    {
        super::git_mount::overlay_in_play(paths.iter().copied(), refused, mounts.as_deref())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (paths, refused, mounts);
        false
    }
}
