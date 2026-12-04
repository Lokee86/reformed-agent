use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{AtFlags, FileType, CWD};

use super::fs::stat_id;
use super::roots::{
    has_refused_ancestor_id, is_refused_dev_ino, same_root_prefix, DevIno, RefusedEntry,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MountInfo {
    pub(crate) mount_id: u64,
    pub(crate) parent_id: u64,
    pub(crate) dev: u64,
    pub(crate) root: PathBuf,
    pub(crate) mount_point: PathBuf,
    /// The filesystem type, the first field after the `-` separator.
    pub(crate) fstype: String,
}

fn unescape_mount_field(raw: &[u8]) -> PathBuf {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'\\'
            && i + 3 < raw.len()
            && matches!(raw[i + 1], b'0'..=b'3')
            && matches!(raw[i + 2], b'0'..=b'7')
            && matches!(raw[i + 3], b'0'..=b'7')
        {
            let v = (raw[i + 1] - b'0') * 64 + (raw[i + 2] - b'0') * 8 + (raw[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    PathBuf::from(OsString::from_vec(out))
}

fn parse_mountinfo_line(line: &[u8]) -> Option<MountInfo> {
    let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
    // A whole record: six fixed fields, any optional ones, the `-` separator, then the type, the
    // source and the super options, and nothing more. Only the source may be empty.
    let sep = fields.iter().position(|f| *f == b"-")?;
    let whole = sep >= 6 && fields.len() == sep + 4;
    let empty = |(i, f): (usize, &&[u8])| f.is_empty() && i != sep + 2;
    if !whole || fields.iter().enumerate().any(empty) {
        return None;
    }
    let (root_raw, mp_raw) = (fields[3], fields[4]);
    let fstype = std::str::from_utf8(fields[sep + 1]).ok()?.to_owned();
    let mount_id = std::str::from_utf8(fields[0]).ok()?.parse().ok()?;
    let parent_id = std::str::from_utf8(fields[1]).ok()?.parse().ok()?;
    let dev_str = std::str::from_utf8(fields[2]).ok()?;
    let (maj_s, min_s) = dev_str.split_once(':')?;
    let dev = rustix::fs::makedev(maj_s.parse().ok()?, min_s.parse().ok()?);
    Some(MountInfo {
        mount_id,
        parent_id,
        dev,
        root: unescape_mount_field(root_raw),
        mount_point: unescape_mount_field(mp_raw),
        fstype,
    })
}

/// Parses the kernel's mount table, read whole. Refuses a table that was cut short, an empty
/// line, and a record with a missing, extra or empty field other than the mount source; what a
/// complete field says is the kernel's word and is not judged here.
pub(crate) fn parse_mountinfo(bytes: &[u8]) -> Option<Vec<MountInfo>> {
    // Every record ends in a line break, so a table without one at its end was cut short.
    bytes
        .strip_suffix(b"\n")?
        .split(|&b| b == b'\n')
        .map(parse_mountinfo_line)
        .collect()
}

pub(crate) fn read_self_mountinfo() -> Option<Vec<MountInfo>> {
    std::fs::read("/proc/self/mountinfo")
        .ok()
        .and_then(|bytes| parse_mountinfo(&bytes))
}

fn longest_covering_mount<'a>(
    path: &Path,
    mounts: &'a [MountInfo],
    icase: bool,
) -> Option<&'a MountInfo> {
    let max_len = mounts
        .iter()
        .filter(|m| same_root_prefix(path, &m.mount_point, icase))
        .map(|m| m.mount_point.as_os_str().len())
        .max()?;
    let candidates: Vec<&MountInfo> = mounts
        .iter()
        .filter(|m| {
            m.mount_point.as_os_str().len() == max_len
                && same_root_prefix(path, &m.mount_point, icase)
        })
        .collect();
    if candidates.len() == 1 {
        return Some(candidates[0]);
    }
    let mut unshadowed = candidates
        .iter()
        .copied()
        .filter(|m| !candidates.iter().any(|o| o.parent_id == m.mount_id));
    let chosen = unshadowed.next()?;
    if unshadowed.next().is_some() {
        return None;
    }
    if rustix::fs::statat(CWD, &chosen.mount_point, AtFlags::SYMLINK_NOFOLLOW)
        .is_ok_and(|st| i128::from(chosen.dev) != i128::from(st.st_dev))
    {
        return None;
    }
    Some(chosen)
}

fn fs_internal_path(path: &Path, mount: &MountInfo) -> PathBuf {
    let skip = mount.mount_point.components().count();
    let mut out = mount.root.clone();
    for part in path.components().skip(skip) {
        if let Component::Normal(seg) = part {
            out.push(seg);
        }
    }
    out
}

fn fs_subtree_overlaps(
    dev: u64,
    fs_path: &Path,
    is_dir: bool,
    refused: &[RefusedEntry],
    mounts: &[MountInfo],
) -> bool {
    let dev_i = i128::from(dev);
    refused.iter().any(|r| {
        let Some(rm) = longest_covering_mount(&r.path, mounts, r.case_insensitive) else {
            return true;
        };
        if r.dev_ino.is_some_and(|(d, _)| d == dev_i && rm.dev != dev) {
            return true;
        }
        let direct = rm.dev == dev && {
            let r_fs = fs_internal_path(&r.path, rm);
            same_root_prefix(fs_path, &r_fs, r.case_insensitive)
                || (is_dir && same_root_prefix(&r_fs, fs_path, r.case_insensitive))
        };
        direct
            || mounts.iter().any(|sub_r| {
                sub_r.mount_point != r.path
                    && same_root_prefix(&sub_r.mount_point, &r.path, r.case_insensitive)
                    && sub_r.dev == dev
                    && (same_root_prefix(fs_path, &sub_r.root, r.case_insensitive)
                        || (is_dir && same_root_prefix(&sub_r.root, fs_path, r.case_insensitive)))
            })
    })
}

fn submount_overlaps_refused(
    sub: &MountInfo,
    refused: &[RefusedEntry],
    refused_ids: &[DevIno],
    mounts: &[MountInfo],
) -> bool {
    if refused.iter().any(|r| {
        same_root_prefix(&sub.mount_point, &r.path, r.case_insensitive)
            || same_root_prefix(&r.path, &sub.mount_point, r.case_insensitive)
    }) {
        return true;
    }
    let Ok(st) = rustix::fs::statat(CWD, &sub.mount_point, AtFlags::SYMLINK_NOFOLLOW) else {
        return true;
    };
    is_refused_dev_ino(stat_id(&st), refused_ids)
        || has_refused_ancestor_id(&sub.mount_point, None, refused_ids)
        || fs_subtree_overlaps(
            sub.dev,
            &sub.root,
            FileType::from_raw_mode(st.st_mode) == FileType::Directory,
            refused,
            mounts,
        )
}

/// Checks `/proc/self/mountinfo` so a Landlock-granted directory or file cannot expose a refused
/// path or filesystem subtree via bind mounts or mount aliases. Fails closed if `mountinfo` is
/// unavailable when `refused` is non-empty.
pub(crate) fn mount_overlaps_refused(
    granted: &Path,
    is_dir: bool,
    refused: &[RefusedEntry],
    mountinfo: Option<&[MountInfo]>,
) -> bool {
    if refused.is_empty() {
        return false;
    }
    let Some(mounts) = mountinfo else {
        return true;
    };
    let Some(active) = longest_covering_mount(granted, mounts, false) else {
        return true;
    };
    let granted_fs = fs_internal_path(granted, active);
    if fs_subtree_overlaps(active.dev, &granted_fs, is_dir, refused, mounts) {
        return true;
    }
    let refused_ids: Vec<DevIno> = refused.iter().filter_map(|r| r.dev_ino).collect();
    is_dir
        && mounts.iter().any(|sub| {
            sub.mount_point != granted
                && same_root_prefix(&sub.mount_point, granted, false)
                && submount_overlaps_refused(sub, refused, &refused_ids, mounts)
        })
}

/// Whether an overlay mount covers, or lies beneath, one of `paths` or a refused folder. Landlock
/// treats an overlay's layers as separate hierarchies, and its file identities differ between
/// layers, so neither the sandbox nor the alias checks can be relied on there. `true` when
/// `mountinfo` cannot say; `false` when nothing is refused.
pub(crate) fn overlay_in_play<'a>(
    paths: impl IntoIterator<Item = &'a Path>,
    refused: &'a [RefusedEntry],
    mountinfo: Option<&[MountInfo]>,
) -> bool {
    if refused.is_empty() {
        return false;
    }
    let Some(mounts) = mountinfo else {
        return true;
    };
    let refused_paths = refused.iter().map(|r| r.path.as_path());
    paths.into_iter().chain(refused_paths).any(|path| {
        longest_covering_mount(path, mounts, false).is_none_or(|m| m.fstype == "overlay")
            || mounts
                .iter()
                .any(|m| m.fstype == "overlay" && m.mount_point.starts_with(path))
    })
}
