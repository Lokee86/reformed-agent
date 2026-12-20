//! The walk through an existing folder: each folder listed through its open
//! handle and each entry opened by its file id, never by path.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES,
    ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::{SetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo, FileIdType,
    GetFileInformationByHandleEx, OpenFileById, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_ID_BOTH_DIR_INFO, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
    WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::SystemServices::MAXIMUM_ALLOWED;

use super::{at, sddl, sid_string, Current, Descriptor, Walk};

/// A file or folder open to be made owner-only, with WRITE_OWNER as well
/// when another account owns it.
pub(in crate::owner_only) struct Narrowing<'a> {
    path: &'a Path,
    pub(super) file: File,
    owner: String,
    take: bool,
}

impl<'a> Narrowing<'a> {
    /// `opened` is `path` opened with READ_CONTROL; `reopen` opens the
    /// same entry again with the access it is given.
    pub(in crate::owner_only) fn start(
        path: &'a Path,
        opened: &File,
        user: &str,
        reopen: impl FnOnce(u32) -> io::Result<File>,
    ) -> io::Result<Self> {
        let owner = Current::read(opened)
            .and_then(|held| sid_string(held.owner))
            .map_err(|err| at(path, err))?;
        let take = owner != user;
        let mut access = READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES;
        if take {
            access |= WRITE_OWNER;
        }
        // SetSecurityInfo passes a folder's inheritable entries on to what
        // it holds, walking it itself, unless the handle was opened with
        // MAXIMUM_ALLOWED; what it decides on is the rights the handle was
        // granted, and that it stops is shown only for a handle granted
        // every right. The walk narrows each entry itself, so only this
        // one may change, even if the folder has since become a junction.
        // The rights named above are still required: an open that cannot
        // have all of them fails.
        let meta = opened.metadata().map_err(|err| at(path, err))?;
        if meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            access |= MAXIMUM_ALLOWED;
        }
        let refuse = |err| refusal(path, &owner, err);
        let file = reopen(access).map_err(refuse)?;
        let same = match (
            crate::file_identity_from_file(opened),
            crate::file_identity_from_file(&file),
        ) {
            (Some(a), Some(b)) => a.same_file(&b),
            _ => false,
        };
        if !same {
            return Err(refuse(io::Error::other("it was replaced whilst opened")));
        }
        Ok(Self {
            path,
            file,
            owner,
            take,
        })
    }

    pub(in crate::owner_only) fn finish(self, ours: &Descriptor) -> io::Result<()> {
        let (owner, dacl) = ours.parts()?;
        let mut what = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        if self.take {
            what |= OWNER_SECURITY_INFORMATION;
        }
        // SAFETY: the handle is open with WRITE_DAC, and with WRITE_OWNER
        // when the owner is set; `owner` and `dacl` point into the live
        // descriptor.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let status = unsafe {
            SetSecurityInfo(
                self.file.as_raw_handle(),
                SE_FILE_OBJECT,
                what,
                if self.take { owner } else { null_mut() },
                null_mut(),
                dacl,
                null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            let err = io::Error::from_raw_os_error(status as i32);
            return Err(refusal(self.path, &self.owner, err));
        }
        Ok(())
    }
}

fn refusal(path: &Path, owner: &str, err: io::Error) -> io::Error {
    io::Error::new(
        err.kind(),
        format!(
            "{} cannot be made owner-only whilst {owner} owns it: {err}",
            path.display()
        ),
    )
}

fn too_big(dir: &Path, walk: Walk) -> io::Error {
    io::Error::other(format!(
        "{} lies in a tree deeper than {} folders or larger than {} entries; \
         refusing to leave any of it open",
        dir.display(),
        walk.depth,
        walk.entries
    ))
}

/// Counts one entry `depth` folders below the walk's start against `walk`.
fn take_one(
    dir: &Path,
    folder: bool,
    depth: usize,
    walk: Walk,
    left: &mut usize,
) -> io::Result<()> {
    if *left == 0 || (folder && depth > walk.depth) {
        return Err(too_big(dir, walk));
    }
    *left -= 1;
    Ok(())
}

/// One entry of a folder listing.
pub(in crate::owner_only) struct Entry {
    pub(in crate::owner_only) name: OsString,
    pub(in crate::owner_only) id: i64,
    /// A folder that is no reparse point, as the listing saw it.
    pub(in crate::owner_only) folder: bool,
}

/// What the folder `dir` is open on holds, read through that handle, so a
/// folder moved away or replaced by a junction since it was opened is
/// never listed by its path. Listing stops once it holds more than `room`
/// entries, which the caller's count then refuses, so a huge folder costs
/// no more than one call's worth past the bound.
pub(in crate::owner_only) fn list(dir: &File, room: usize) -> io::Result<Vec<Entry>> {
    // 8-byte aligned, as FILE_ID_BOTH_DIR_INFO must be.
    let mut buf = vec![0u64; 8192];
    let size = size_of_val(buf.as_slice());
    let mut class = FileIdBothDirectoryRestartInfo;
    let mut entries = Vec::new();
    while entries.len() <= room {
        // SAFETY: the handle is open on a folder for the synchronous call,
        // and `buf` is writable for the size passed.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let ok = unsafe {
            GetFileInformationByHandleEx(
                dir.as_raw_handle(),
                class,
                buf.as_mut_ptr().cast(),
                size as u32,
            )
        } != 0;
        if !ok {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                return Ok(entries);
            }
            return Err(err);
        }
        // Later calls go on from the last entry returned.
        class = FileIdBothDirectoryInfo;
        let bytes: Vec<u8> = buf.iter().flat_map(|word| word.to_ne_bytes()).collect();
        records(&bytes, &mut entries)?;
    }
    Ok(entries)
}

/// Adds the FILE_ID_BOTH_DIR_INFO records of one listing call, `bytes`, to
/// `entries`. Each field used is read singly and only from within `bytes`,
/// so a record near the end, or an offset or length past it, cannot make a
/// read overrun; it is an error.
pub(in crate::owner_only) fn records(bytes: &[u8], entries: &mut Vec<Entry>) -> io::Result<()> {
    use std::mem::offset_of;
    type Info = FILE_ID_BOTH_DIR_INFO;
    let read = |at: usize, len: usize| {
        at.checked_add(len)
            .and_then(|end| bytes.get(at..end))
            .ok_or_else(|| io::Error::other("a folder listing ran past its buffer"))
    };
    let word = |at: usize| -> io::Result<u32> {
        let mut word = [0; 4];
        word.copy_from_slice(read(at, 4)?);
        Ok(u32::from_ne_bytes(word))
    };
    let mut at = 0usize;
    loop {
        let next = word(at + offset_of!(Info, NextEntryOffset))?;
        let attributes = word(at + offset_of!(Info, FileAttributes))?;
        let name_len = word(at + offset_of!(Info, FileNameLength))? as usize;
        let mut id = [0; 8];
        id.copy_from_slice(read(at + offset_of!(Info, FileId), 8)?);
        let name: Vec<u16> = read(at + offset_of!(Info, FileName), name_len)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|unit| u16::from_ne_bytes(*unit))
            .collect();
        if name != [0x2e] && name != [0x2e, 0x2e] {
            entries.push(Entry {
                name: OsString::from_wide(&name),
                id: i64::from_ne_bytes(id),
                folder: attributes & FILE_ATTRIBUTE_DIRECTORY != 0
                    && attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            });
        }
        match next {
            0 => return Ok(()),
            next => at += next as usize,
        }
    }
}

/// The file or folder `id` names on `dir`'s volume, opened without
/// following a reparse point and without any path.
pub(in crate::owner_only) fn open_by_id(dir: &File, id: i64, access: u32) -> io::Result<File> {
    let descriptor = FILE_ID_DESCRIPTOR {
        dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: id },
    };
    // SAFETY: `dir` is an open handle on the volume and `descriptor` a
    // live FILE_ID_DESCRIPTOR of the size it states; the security
    // attributes parameter is reserved and passed null.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let handle = unsafe {
        OpenFileById(
            dir.as_raw_handle(),
            &descriptor,
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle is new, valid and owned by nothing else.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Whether `err`, from opening entry `id` of `dir`, means the entry went
/// after the listing: only an id absent from a new listing counts as gone.
/// An entry this account is denied still lists, so it fails the call, as
/// does an id the volume cannot open; so does a file deleted whilst still
/// open whose name still lists, and the next call walks it again. A new
/// listing longer than `room` proves nothing, so that fails it too.
pub(in crate::owner_only) fn vanished(
    dir: &File,
    id: i64,
    err: &io::Error,
    room: usize,
) -> io::Result<bool> {
    let code = err.raw_os_error().map(|code| code as u32);
    if !matches!(
        code,
        Some(
            ERROR_ACCESS_DENIED
                | ERROR_FILE_NOT_FOUND
                | ERROR_PATH_NOT_FOUND
                | ERROR_INVALID_PARAMETER
        )
    ) {
        return Ok(false);
    }
    let listed = list(dir, room)?;
    Ok(listed.len() <= room && !listed.iter().any(|entry| entry.id == id))
}

/// Counts what `dir` holds against `walk` before anything is changed. A
/// folder this account cannot list yet is counted but not entered; the
/// narrowing pass still stops at the bound.
fn count(dir: &File, shown: &Path, depth: usize, walk: Walk, left: &mut usize) -> io::Result<()> {
    count_with(dir, shown, depth, walk, left, &open_by_id)
}

pub(in crate::owner_only) fn count_with(
    dir: &File,
    shown: &Path,
    depth: usize,
    walk: Walk,
    left: &mut usize,
    open_entry: &impl Fn(&File, i64, u32) -> io::Result<File>,
) -> io::Result<()> {
    for entry in list(dir, *left).map_err(|err| at(shown, err))? {
        take_one(shown, entry.folder, depth, walk, left)?;
        if entry.folder {
            if let Ok(inner) = open_entry(dir, entry.id, FILE_LIST_DIRECTORY) {
                count_with(
                    &inner,
                    &shown.join(&entry.name),
                    depth + 1,
                    walk,
                    left,
                    open_entry,
                )?;
            }
        }
    }
    Ok(())
}

pub(in crate::owner_only) struct NarrowContext<'a> {
    pub(in crate::owner_only) user: &'a str,
    pub(in crate::owner_only) ours: (&'a Descriptor, &'a Descriptor),
    pub(in crate::owner_only) walk: Walk,
    pub(in crate::owner_only) open_entry: &'a dyn Fn(&File, i64, u32) -> io::Result<File>,
}

/// Narrows what the folder `dir` is open on holds, deepest first, each
/// entry opened by its id through `dir`; `shown` names `dir` in errors
/// and `depth` is how deep its entries lie below the walk's start.
fn narrow_within(
    dir: &File,
    shown: &Path,
    user: &str,
    ours: (&Descriptor, &Descriptor),
    depth: usize,
    walk: Walk,
    left: &mut usize,
) -> io::Result<()> {
    let ctx = NarrowContext {
        user,
        ours,
        walk,
        open_entry: &open_by_id,
    };
    narrow_within_with(dir, shown, depth, left, &ctx)
}

pub(in crate::owner_only) fn narrow_within_with(
    dir: &File,
    shown: &Path,
    depth: usize,
    left: &mut usize,
    ctx: &NarrowContext<'_>,
) -> io::Result<()> {
    for entry in list(dir, *left).map_err(|err| at(shown, err))? {
        // Every entry listed is counted, as `count` counts it, so a listing
        // cut short at the bound always ends in an error.
        take_one(shown, entry.folder, depth, ctx.walk, left)?;
        let path = shown.join(&entry.name);
        let opened = match (ctx.open_entry)(dir, entry.id, READ_CONTROL | FILE_READ_ATTRIBUTES) {
            Ok(opened) => opened,
            Err(err)
                if vanished(dir, entry.id, &err, ctx.walk.entries).map_err(|e| at(shown, e))? =>
            {
                continue
            }
            Err(err) => return Err(at(&path, err)),
        };
        let meta = opened.metadata().map_err(|err| at(&path, err))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        // Entered only as `count` enters it: a folder that is no reparse
        // point, as the listing saw it and as its handle shows it now.
        let folder = meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0;
        let identity = crate::file_identity_from_file(&opened)
            .ok_or_else(|| at(&path, io::Error::other("its file id could not be read")))?;
        if identity.file != entry.id as u64 || folder != entry.folder {
            return Err(at(
                &path,
                io::Error::other("it changed whilst its folder was walked"),
            ));
        }
        if !meta.is_dir() && identity.links > 1 {
            return Err(at(
                &path,
                io::Error::other(format!(
                    "{} hard links name it; refusing to change a file shared with another name",
                    identity.links
                )),
            ));
        }
        let list_too = if folder { FILE_LIST_DIRECTORY } else { 0 };
        let narrowing = Narrowing::start(&path, &opened, ctx.user, |access| {
            (ctx.open_entry)(dir, entry.id, access | list_too)
        })?;
        if folder {
            narrow_within_with(&narrowing.file, &path, depth + 1, left, ctx)?;
        }
        let descriptor = if meta.is_dir() {
            ctx.ours.1
        } else {
            ctx.ours.0
        };
        narrowing.finish(descriptor)?;
    }
    Ok(())
}

/// Narrows what the folder `dir` is open on holds, not the folder itself,
/// once a read-only pass has found the tree within `walk`; `shown` names
/// it in errors. `dir` must be open with FILE_LIST_DIRECTORY.
pub(in crate::owner_only) fn narrow_held(
    dir: &File,
    shown: &Path,
    user: &str,
    walk: Walk,
) -> io::Result<()> {
    let mut left = walk.entries;
    count(dir, shown, 1, walk, &mut left)?;
    let file = Descriptor::parse(&sddl(user, false))?;
    let folder = Descriptor::parse(&sddl(user, true))?;
    let mut left = walk.entries;
    narrow_within(dir, shown, user, (&file, &folder), 1, walk, &mut left)
}
