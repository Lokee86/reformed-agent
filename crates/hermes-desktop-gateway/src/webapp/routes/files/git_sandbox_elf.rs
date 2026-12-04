//! The objects git loads to start: found from its ELF dependencies, and pinned and checked against
//! the refused trees before a byte of one is read.

use std::collections::HashSet;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, CWD};

use super::fs::{fd_real_path, stat_id};
use super::git_mount::{mount_overlaps_refused, overlay_in_play, read_self_mountinfo, MountInfo};
use super::git_sandbox::{probe_guard, resolve_git_binary, run_git_capped, SandboxedGit};
use super::git_sandbox_linux::{
    build_probe_command, landlock_abi, ruleset_spec_for_abi, ACCESS_READ_EXEC_FILE,
    ACCESS_READ_FILE,
};
use super::git_walk::dir_clean_of_refused_files;
use super::roots::{any_ancestor_refused_id, same_root_prefix, DevIno, RefusedEntry};
use hermes_core::git::LazyFetchGuard;

/// The Debian multiarch tuple for a Rust `std::env::consts::ARCH` value.
pub(crate) fn multiarch(arch: &str, little_endian: bool) -> String {
    match (arch, little_endian) {
        ("powerpc64", true) => "powerpc64le-linux-gnu".into(),
        _ => format!("{arch}-linux-gnu"),
    }
}

/// Where an object's `DT_NEEDED` names are looked up, in order: its absolute search entries
/// (`$ORIGIN` ones are skipped), then the default library directories. Only the object's own
/// entries are used, though the loader also searches the `DT_RPATH` of the objects that loaded
/// it: a library found only there is not granted, so git fails to start.
fn lib_dirs(search: &[String]) -> Vec<PathBuf> {
    let tuple = multiarch(std::env::consts::ARCH, cfg!(target_endian = "little"));
    let defaults = [
        format!("/lib/{tuple}"),
        format!("/usr/lib/{tuple}"),
        "/lib64".into(),
        "/usr/lib64".into(),
        "/lib".into(),
        "/usr/lib".into(),
        "/usr/local/lib".into(),
    ];
    search
        .iter()
        .flat_map(|s| s.split(':'))
        .filter(|dir| dir.starts_with('/') && !dir.contains('$'))
        .map(String::from)
        .chain(defaults)
        .map(PathBuf::from)
        .collect()
}
const PT_LOAD: u64 = 1;
const PT_DYNAMIC: u64 = 2;
const PT_INTERP: u64 = 3;
const DT_NEEDED: u64 = 1;
const DT_STRTAB: u64 = 5;
const DT_RPATH: u64 = 15;
const DT_RUNPATH: u64 = 29;

fn le(img: &[u8], at: usize, n: usize) -> Option<u64> {
    let bytes = img.get(at..at.checked_add(n)?)?;
    Some(
        bytes
            .iter()
            .rev()
            .fold(0, |acc, &b| (acc << 8) | u64::from(b)),
    )
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct ElfDeps {
    /// The loader (`PT_INTERP`).
    pub(crate) interp: Option<String>,
    pub(crate) needed: Vec<String>,
    /// The raw `DT_RUNPATH` strings, or the `DT_RPATH` ones when there is no `DT_RUNPATH`, as
    /// the loader ignores `DT_RPATH` then.
    pub(crate) search: Vec<String>,
}

/// The loader and dynamic dependencies of a little-endian ELF64 image.
pub(crate) fn elf_deps(img: &[u8]) -> Option<ElfDeps> {
    if !img.starts_with(b"\x7fELF\x02\x01") {
        return None;
    }
    let phoff = usize::try_from(le(img, 0x20, 8)?).ok()?;
    let phdrs = (0..le(img, 0x38, 2)? as usize)
        .map(|i| {
            let p = phoff.checked_add(i * 56)?;
            // p_type, p_offset, p_vaddr, p_filesz
            Some([
                le(img, p, 4)?,
                le(img, p + 8, 8)?,
                le(img, p + 16, 8)?,
                le(img, p + 32, 8)?,
            ])
        })
        .collect::<Option<Vec<_>>>()?;
    let cstr = |off: u64| {
        let s = img.get(usize::try_from(off).ok()?..)?;
        let end = s.iter().position(|&b| b == 0)?;
        Some(String::from_utf8_lossy(&s[..end]).into_owned())
    };
    let interp = phdrs
        .iter()
        .find(|p| p[0] == PT_INTERP)
        .and_then(|p| cstr(p[1]));
    let Some(dynamic) = phdrs.iter().find(|p| p[0] == PT_DYNAMIC) else {
        return Some(ElfDeps {
            interp,
            ..ElfDeps::default()
        });
    };
    let entries: Vec<(u64, u64)> = (0..dynamic[3] / 16)
        .map_while(|i| {
            let at = usize::try_from(dynamic[1].checked_add(i * 16)?).ok()?;
            Some((le(img, at, 8)?, le(img, at + 8, 8)?))
        })
        .take_while(|&(tag, _)| tag != 0)
        .collect();
    let strtab = entries.iter().find(|e| e.0 == DT_STRTAB)?.1;
    let load = phdrs
        .iter()
        .find(|p| p[0] == PT_LOAD && p[2] <= strtab && strtab - p[2] < p[3])?;
    let base = (strtab - load[2]).checked_add(load[1])?;
    let strings = |tag: u64| -> Vec<String> {
        entries
            .iter()
            .filter(|e| e.0 == tag)
            .filter_map(|e| cstr(base.checked_add(e.1)?))
            .collect()
    };
    let runpath = strings(DT_RUNPATH);
    let search = if runpath.is_empty() {
        strings(DT_RPATH)
    } else {
        runpath
    };
    Some(ElfDeps {
        interp,
        needed: strings(DT_NEEDED),
        search,
    })
}

/// musl reads its search path from `/etc/ld-musl-<arch>.path`, named after its loader.
pub(crate) fn musl_path_file(interp: &str) -> Option<PathBuf> {
    let name = Path::new(interp).file_name()?.to_str()?;
    let arch = name.strip_prefix("ld-musl-")?.strip_suffix(".so.1")?;
    Some(PathBuf::from(format!("/etc/ld-musl-{arch}.path")))
}

/// Reads the object an `O_PATH` descriptor pins: its `/proc/self/fd` link reopens that inode, not
/// whatever now sits at the path.
pub(crate) fn read_pinned(fd: &OwnedFd) -> Option<Vec<u8>> {
    std::fs::read(format!("/proc/self/fd/{}", fd.as_raw_fd())).ok()
}

fn runtime_path_overlaps_refused(
    path: &Path,
    real: &Path,
    id: DevIno,
    is_dir: bool,
    refused: &[RefusedEntry],
) -> bool {
    if any_ancestor_refused_id(real, None, refused) {
        return true;
    }
    refused.iter().any(|r| {
        r.dev_ino == Some(id)
            || same_root_prefix(real, &r.path, r.case_insensitive)
            || same_root_prefix(path, &r.path, r.case_insensitive)
            || (is_dir
                && (same_root_prefix(&r.path, real, r.case_insensitive)
                    || same_root_prefix(&r.path, path, r.case_insensitive)))
    })
}

pub(crate) fn hardlinked_refused_file_ids(refused: &[RefusedEntry]) -> Vec<DevIno> {
    refused
        .iter()
        .filter(|r| r.is_file)
        .filter_map(
            |r| match rustix::fs::statat(CWD, &r.path, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => Some(r.dev_ino.unwrap_or_else(|| stat_id(&st))),
                Err(_) => r.dev_ino,
            },
        )
        .collect()
}

/// Device numbers cannot show that a hard link is out of the tree (overlayfs reports a
/// directory's and a file's devices differently), and a link count can understate the links, so
/// the pinned tree is walked for every refused file and every file in a refused folder,
/// `tree_ids`.
fn runtime_dir_clean(
    dir_fd: &OwnedFd,
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
) -> bool {
    let mut ids = hardlinked_refused_file_ids(refused);
    ids.extend(tree_ids);
    dir_clean_of_refused_files(dir_fd, &ids, Instant::now() + Duration::from_secs(2))
}

/// Opens `path` with `O_PATH`, which reads none of its bytes, and checks the pinned object's type,
/// identity and mount aliases against `refused` and the files in refused folders, `tree_ids`:
/// `None` refuses it, `Some(None)` means it is missing.
pub(crate) fn pin_system_path(
    path: &Path,
    want: FileType,
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
    mountinfo: Option<&[MountInfo]>,
) -> Option<Option<OwnedFd>> {
    let fd = match rustix::fs::open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => return Some(None),
        Err(_) => return None,
    };
    let st = rustix::fs::fstat(&fd).ok()?;
    let file_type = FileType::from_raw_mode(st.st_mode);
    let is_dir = file_type == FileType::Directory;
    let real = fd_real_path(&fd)?;
    // Only the expected type is granted: anything swapped in after a caller's check is refused.
    if file_type != want
        || tree_ids.contains(&stat_id(&st))
        || runtime_path_overlaps_refused(path, &real, stat_id(&st), is_dir, refused)
        || mount_overlaps_refused(&real, is_dir, refused, mountinfo)
        || overlay_in_play([real.as_path()], refused, mountinfo)
        || (is_dir && !runtime_dir_clean(&fd, refused, tree_ids))
    {
        return None;
    }
    Some(Some(fd))
}

/// The lazy-fetch guard of a git that can start sandboxed, probed in that sandbox by `deadline`.
/// Checked before any git starts, the probe included: the kernel has a Landlock ABI, no overlay
/// covers or lies beneath a refused folder, and git and every object it loads pin and parse clear
/// of `refused` and of the files in refused folders, `tree_ids`.
pub(crate) fn sandbox_ready(
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
    deadline: Instant,
) -> Option<LazyFetchGuard> {
    let mounts = (!refused.is_empty()).then(read_self_mountinfo).flatten();
    sandbox_ready_with(
        landlock_abi(),
        refused,
        tree_ids,
        mounts.as_deref(),
        |cmd, args| run_git_capped(cmd, args, deadline),
    )
}

/// [`sandbox_ready`] for the Landlock ABI `abi` and the mount table `mounts`, running each
/// sandboxed probe with `run`.
pub(crate) fn sandbox_ready_with(
    abi: i64,
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
    mounts: Option<&[MountInfo]>,
    mut run: impl FnMut(SandboxedGit, &[&str]) -> Option<(bool, Vec<u8>)>,
) -> Option<LazyFetchGuard> {
    ruleset_spec_for_abi(abi)?;
    if overlay_in_play([], refused, mounts) {
        return None;
    }
    let git_bin = resolve_git_binary()?;
    runtime_files_with(&git_bin, refused, tree_ids, mounts, read_pinned)?;
    probe_guard(|args| run(build_probe_command(&git_bin, abi, refused, tree_ids)?, args))
}

/// Each file `git_bin` needs to start, with its access: `/etc/ld.so.cache` and musl's
/// `/etc/ld-musl-<arch>.path` are read, the loader and every shared object `git_bin` loads are
/// read and executed. The sandbox grants these files, never a library tree. `None` when one of
/// them is refused, or `git_bin` or an object it loads is missing, unreadable or not a 64-bit
/// little-endian ELF: each is pinned and checked before a byte of it is read.
#[cfg(test)]
pub(crate) fn runtime_files(
    git_bin: &Path,
    refused: &[RefusedEntry],
    mounts: Option<&[MountInfo]>,
) -> Option<Vec<(PathBuf, u64)>> {
    runtime_files_with(git_bin, refused, &HashSet::new(), mounts, read_pinned)
}

/// The runtime files of `git_bin`, none of them a file in a refused folder (`tree_ids`), reading
/// each pinned object with `read`.
pub(crate) fn runtime_files_with(
    git_bin: &Path,
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
    mounts: Option<&[MountInfo]>,
    mut read: impl FnMut(&OwnedFd) -> Option<Vec<u8>>,
) -> Option<Vec<(PathBuf, u64)>> {
    let mut files = vec![(PathBuf::from("/etc/ld.so.cache"), ACCESS_READ_FILE)];
    let mut queue = vec![git_bin.to_path_buf()];
    while let Some(obj) = queue.pop() {
        let Some(deps) = pin_system_path(&obj, FileType::RegularFile, refused, tree_ids, mounts)
            .flatten()
            .and_then(|fd| read(&fd))
            .as_deref()
            .and_then(elf_deps)
        else {
            static UNUSABLE: Once = Once::new();
            UNUSABLE.call_once(|| {
                let why = format!(
                    "{} is refused, unreadable or not a 64-bit little-endian ELF, so git does not start",
                    obj.display()
                );
                tracing::warn!("{why}");
            });
            return None;
        };
        let new: Vec<(PathBuf, u64)> = object_deps(&obj, deps)
            .into_iter()
            .filter(|dep| !files.contains(dep))
            .collect();
        let objects = new
            .iter()
            .filter(|(_, access)| *access == ACCESS_READ_EXEC_FILE);
        queue.extend(objects.map(|(path, _)| path.clone()));
        files.extend(new);
    }
    // The read-only files are pinned and checked too, never parsed; a missing one is not granted.
    let read_only = files
        .iter()
        .filter(|(_, access)| *access == ACCESS_READ_FILE);
    for (path, _) in read_only {
        pin_system_path(path, FileType::RegularFile, refused, tree_ids, mounts)?;
    }
    Some(files)
}

/// The files `obj`, whose dependencies are `deps`, needs: its loader and musl's search path file
/// when present, and each library found by name.
fn object_deps(obj: &Path, deps: ElfDeps) -> Vec<(PathBuf, u64)> {
    let dirs = lib_dirs(&deps.search);
    // A name with a slash is a path the loader opens as it is: never granted.
    let libs = deps
        .needed
        .into_iter()
        .filter(|name| !name.contains('/'))
        .filter_map(|name| {
            let lib = dirs.iter().map(|dir| dir.join(&name)).find(|p| p.is_file());
            static MISSING: Once = Once::new();
            if lib.is_none() {
                MISSING.call_once(|| {
                    let why = format!(
                        "{name}, needed by {}, was not found: the sandboxed git may not start",
                        obj.display()
                    );
                    tracing::warn!("{why}");
                });
            }
            lib
        });
    let musl = deps
        .interp
        .as_deref()
        .and_then(musl_path_file)
        .filter(|p| p.is_file())
        .map(|p| (p, ACCESS_READ_FILE));
    let interp = deps
        .interp
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_file());
    let objects = interp.into_iter().chain(libs);
    musl.into_iter()
        .chain(objects.map(|p| (p, ACCESS_READ_EXEC_FILE)))
        .collect()
}
