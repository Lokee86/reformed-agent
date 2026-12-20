//! `file.attach`: writes a file the desktop sends as a base64 `data_url` to
//! `<working folder>/.hermes/attachments/`, so the next prompt can name it with an `@file:`
//! reference, which the agent confines to the working folder.
//!
//! `file.attach` reads no host path a client names: in remote mode the desktop always sends
//! the bytes. (`image.attach` does read one, as upstream's does; see `chat/images.rs`.)

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use base64::Engine as _;

/// The attachments folder, from the working folder down.
const FOLDERS: [&str; 2] = [".hermes", "attachments"];

/// Largest file `file.attach` writes, as upstream (`_ATTACHMENT_MAX_BYTES` in
/// tui_gateway/prompt_attachments.py).
pub(crate) const MAX_ATTACHMENT_BYTES: usize = 256 << 20;

/// Base64 characters decoded at a time: a multiple of 4.
const CHUNK: usize = 64 << 10;

const INVALID: &str = "invalid data_url payload";

/// Device names Windows reserves in any folder, with or without an extension.
const RESERVED: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// A written attachment: where it is and its `@file:` path, relative to the working folder.
pub(crate) struct Staged {
    pub(crate) path: PathBuf,
    pub(crate) name: String,
    pub(crate) ref_path: String,
}

/// Writes `data_url`'s bytes to a new file in `workspace`'s attachments folder, named after
/// `name`. The payload's form is checked before anything is written; a payload that fails to
/// decode leaves no file.
pub(crate) fn stage(workspace: &Path, name: &str, data_url: &str) -> Result<Staged, String> {
    stage_within(workspace, name, data_url, MAX_ATTACHMENT_BYTES)
}

/// `stage`, refusing a payload that decodes to more than `limit` bytes before anything is made.
fn stage_within(
    workspace: &Path,
    name: &str,
    data_url: &str,
    limit: usize,
) -> Result<Staged, String> {
    let payload = base64_payload(data_url).ok_or(INVALID)?;
    if decoded_len(payload) > limit {
        return Err(format!("attachment larger than {limit} bytes"));
    }
    let dir = attachments_folder(workspace)?;
    let (path, file) = create_new(&dir, &file_name(name), false)?;
    if let Err(e) = decode_into(payload, file) {
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ref_path = format!("{}/{}/{name}", FOLDERS[0], FOLDERS[1]);
    Ok(Staged {
        path,
        name,
        ref_path,
    })
}

/// Largest image `image.attach_bytes` takes, decoded, as upstream (`_ATTACH_BYTES_MAX_BYTES`
/// in tui_gateway/prompt_attachments.py).
pub(crate) const MAX_IMAGE_BYTES: usize = 25 << 20;

/// Why an image was not staged, with upstream's error code for each.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ImageError {
    /// 4017: not valid base64, or empty.
    Invalid(String),
    /// 4018: larger than [`MAX_IMAGE_BYTES`].
    TooLarge,
    /// 4016: not a PNG, JPEG, GIF, WebP or BMP image.
    Unsupported,
    /// 5027: the file could not be written.
    Write(String),
}

/// A staged image: where it is, its media type and size.
#[derive(Debug)]
pub(crate) struct StagedImage {
    pub(crate) path: PathBuf,
    pub(crate) mime: &'static str,
    pub(crate) bytes: usize,
}

/// Writes the image `payload` (base64, bare or as a `data:` URL) holds to a new file in
/// `images`, made if absent. The bytes decide the type and the name's extension; the client's
/// name and hints are not used, so it cannot choose where or as what the file lands. Nothing
/// is written for a payload that is refused.
///
/// The folder (when made) and the file are owner-only, whatever the permissions around them.
pub(crate) fn stage_image(images: &Path, payload: &str) -> Result<StagedImage, ImageError> {
    let payload = base64_payload(payload).ok_or_else(|| ImageError::Invalid(INVALID.into()))?;
    if decoded_len(payload) > MAX_IMAGE_BYTES {
        return Err(ImageError::TooLarge);
    }
    let compact: Vec<u8> = payload
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let data = base64::engine::general_purpose::STANDARD
        .decode(compact)
        .map_err(|_| ImageError::Invalid("data is not valid base64".into()))?;
    stage_image_bytes(images, &data)
}

/// Writes the image `data` to a new file in `images`, as [`stage_image`] does once decoded.
pub(crate) fn stage_image_bytes(images: &Path, data: &[u8]) -> Result<StagedImage, ImageError> {
    if data.len() > MAX_IMAGE_BYTES {
        return Err(ImageError::TooLarge);
    }
    if data.is_empty() {
        return Err(ImageError::Invalid("image is empty".into()));
    }
    let (ext, mime) = image_kind(data).ok_or(ImageError::Unsupported)?;
    private_folder(images).map_err(ImageError::Write)?;
    let name = format!("upload_{}.{ext}", uuid::Uuid::new_v4().simple());
    // Owner-only, as upstream's mkstemp on Unix, whatever the folder allows.
    let (path, file) = create_new(images, &name, true).map_err(ImageError::Write)?;
    write_image_file(&path, file, data)?;
    Ok(StagedImage {
        path,
        mime,
        bytes: data.len(),
    })
}

fn write_image_file(path: &Path, mut file: impl Write, data: &[u8]) -> Result<(), ImageError> {
    if let Err(e) = file.write_all(data) {
        let _ = fs::remove_file(path);
        return Err(ImageError::Write(format!("cannot write the image: {e}")));
    }
    Ok(())
}

/// Extension and media type from an image's first bytes.
fn image_kind(data: &[u8]) -> Option<(&'static str, &'static str)> {
    if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some(("png", "image/png"))
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(("jpg", "image/jpeg"))
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some(("gif", "image/gif"))
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP".as_slice()) {
        Some(("webp", "image/webp"))
    } else if data.starts_with(b"BM") {
        Some(("bmp", "image/bmp"))
    } else {
        None
    }
}

/// Creates `dir` and its parents, `dir` itself owner-only when made, and refuses it when it is a
/// link or a file, or on Windows when its volume keeps no file permissions.
pub(crate) fn private_folder(dir: &Path) -> Result<(), String> {
    #[cfg(not(windows))]
    let made = {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)
    };
    #[cfg(windows)]
    let made = dir
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| match owner_only::create_dir(dir) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
            made => made,
        });
    made.map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    // `symlink_metadata` describes a link (a Windows junction included), not its target.
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return Err(format!("{} is not a folder", dir.display()));
    }
    #[cfg(windows)]
    owner_only::require_permissions(dir)
        .map_err(|e| format!("cannot keep {} owner-only: {e}", dir.display()))?;
    Ok(())
}

/// The base64 text of a `data:<type>[;<param>=<value>]...;base64,<data>` URL, or of bare base64
/// as upstream also accepts. `None` for any other `data:` URL.
fn base64_payload(data_url: &str) -> Option<&str> {
    let text = data_url.trim();
    let Some(prefix) = text.get(..5).filter(|p| p.eq_ignore_ascii_case("data:")) else {
        return Some(text);
    };
    let (header, data) = text[prefix.len()..].split_once(',')?;
    let marker = header.len().checked_sub(";base64".len())?;
    header
        .get(marker..)
        .filter(|m| m.eq_ignore_ascii_case(";base64"))
        .map(|_| data)
}

/// The bytes a valid `payload` decodes to; an invalid one fails to decode later.
fn decoded_len(payload: &str) -> usize {
    let (mut chars, mut padding) = (0usize, 0usize);
    for byte in payload.bytes().filter(|b| !b.is_ascii_whitespace()) {
        chars += 1;
        padding = if byte == b'=' { padding + 1 } else { 0 };
    }
    (chars / 4 * 3).saturating_sub(padding.min(2))
}

/// Strictly decodes `payload` (standard alphabet and padding; whitespace ignored, as upstream)
/// into `file`, a chunk at a time, so no decoded copy of the whole file is held.
fn decode_into(payload: &str, mut file: File) -> Result<(), String> {
    let mut chunk = Vec::with_capacity(CHUNK);
    let mut decoded = Vec::with_capacity(CHUNK / 4 * 3);
    let mut write = |chunk: &[u8]| {
        decoded.clear();
        base64::engine::general_purpose::STANDARD
            .decode_vec(chunk, &mut decoded)
            .map_err(|_| INVALID.to_string())?;
        file.write_all(&decoded)
            .map_err(|e| format!("cannot write the attachment: {e}"))
    };
    for byte in payload.bytes().filter(|b| !b.is_ascii_whitespace()) {
        if chunk.len() == CHUNK {
            // More follows, so padding here would end the data early.
            if chunk.last() == Some(&b'=') {
                return Err(INVALID.to_string());
            }
            write(&chunk)?;
            chunk.clear();
        }
        chunk.push(byte);
    }
    write(&chunk)
}

/// Makes the attachments folder, refusing a link or a file anywhere from `workspace` down,
/// as either could put the file outside the working folder.
fn attachments_folder(workspace: &Path) -> Result<PathBuf, String> {
    let mut dir = workspace.to_path_buf();
    for folder in FOLDERS {
        dir.push(folder);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot create {}: {e}", dir.display())),
        }
        // `symlink_metadata` describes a link (a Windows junction included), not its target.
        let is_folder = fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
        if !is_folder {
            return Err(format!("{} is not a folder", dir.display()));
        }
    }
    Ok(dir)
}

/// Creates a new file in `dir` named `name`, or `<stem>-2<ext>` and so on when it is taken.
/// A `private` file is owner-only (mode 0600 on Unix, `owner_only` on Windows); any other
/// takes mode 0666 before the umask on Unix and the folder's permissions on Windows.
fn create_new(dir: &Path, name: &str, private: bool) -> Result<(PathBuf, File), String> {
    create_new_with(dir, name, private, cfg!(windows))
}

fn create_new_with(
    dir: &Path,
    name: &str,
    private: bool,
    check_existing_link: bool,
) -> Result<(PathBuf, File), String> {
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, if private { 0o600 } else { 0o666 });
    let open = |path: &Path| {
        #[cfg(windows)]
        if private {
            return owner_only::create_new(path);
        }
        options.open(path)
    };
    let mut candidate = name.to_string();
    let mut n = 2u64;
    loop {
        let path = dir.join(&candidate);
        // On Windows, create-new follows a dangling link and would create its target, so check
        // symlink_metadata first. On Unix, O_CREAT | O_EXCL already refuses any existing entry.
        if check_existing_link && fs::symlink_metadata(&path).is_ok() {
            candidate = format!("{stem}-{n}{ext}");
            n += 1;
            continue;
        }
        match open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot create {}: {e}", path.display())),
        }
        candidate = format!("{stem}-{n}{ext}");
        n += 1;
    }
}

/// The final component of `name` as a file name that every platform accepts and that an
/// `@file:` reference names unchanged; `attachment` when nothing usable is left.
fn file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    // References end at whitespace and take no quotes, so whitespace becomes `_` too.
    let safe: String = last
        .chars()
        .map(|c| {
            if c.is_control() || c.is_whitespace() || "<>:\"|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut safe = safe.trim_matches('.').to_string();
    let stem = safe.split('.').next().unwrap_or_default();
    if RESERVED.iter().any(|r| stem.eq_ignore_ascii_case(r)) {
        safe.insert(0, '_');
    }
    let names_itself = |n: &str| {
        let path = format!("{}/{}/{n}", FOLDERS[0], FOLDERS[1]);
        let refs = hermes_agent::parse_context_references(&format!("@file:{path}"));
        matches!(refs.as_slice(), [r] if r.target == path && r.line_start.is_none())
    };
    if safe.is_empty() || !names_itself(&safe) {
        return "attachment".to_string();
    }
    safe
}

/// Windows creation with a protected security descriptor, so nothing is inherited from the
/// folders above: full access for the owner, SYSTEM and administrators only, as hermes-cli's
/// `create_private_profile` makes profile folders.
#[cfg(windows)]
pub(crate) mod owner_only {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::Path;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{LocalFree, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, GetVolumeInformationByHandleW, CREATE_NEW,
        FILE_ATTRIBUTE_NORMAL, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;

    /// Protected, and inherited by what a folder holds.
    const OWNER_ONLY: &str = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

    /// Refuses `dir` when its volume keeps no security descriptors (FAT32 or exFAT, say), where
    /// the creates below would succeed without protecting anything.
    pub(super) fn require_permissions(dir: &Path) -> io::Result<()> {
        let folder = OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)?;
        let mut flags = 0;
        // The handle and the flags buffer remain valid for the call.
        let read = unsafe {
            GetVolumeInformationByHandleW(
                folder.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut flags,
                null_mut(),
                0,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        keeps_permissions(flags)
    }

    pub(super) fn keeps_permissions(volume_flags: u32) -> io::Result<()> {
        if volume_flags & FILE_PERSISTENT_ACLS == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the volume keeps no file permissions",
            ));
        }
        Ok(())
    }

    pub(super) fn create_dir(path: &Path) -> io::Result<()> {
        let name = wide(path)?;
        with_sddl(OWNER_ONLY, |security| {
            // The name and attributes remain valid for the synchronous call.
            if unsafe { CreateDirectoryW(name.as_ptr(), security) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })
    }

    /// A new file open for writing, as `OpenOptions::new().write(true).create_new(true)`.
    pub(crate) fn create_new(path: &Path) -> io::Result<File> {
        let name = wide(path)?;
        with_sddl(OWNER_ONLY, |security| {
            let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
            // The name and attributes remain valid for the synchronous call.
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_WRITE,
                    share,
                    security,
                    CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL,
                    null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            // The handle is new, valid and owned by nothing else.
            Ok(unsafe { File::from_raw_handle(handle) })
        })
    }

    pub(super) fn with_sddl<T>(
        sddl: &str,
        create: impl FnOnce(&SECURITY_ATTRIBUTES) -> io::Result<T>,
    ) -> io::Result<T> {
        let sddl: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor = null_mut();
        // The input is NUL-terminated and the output lives until `LocalFree` below.
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        };
        if converted == 0 {
            return Err(io::Error::last_os_error());
        }
        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let created = create(&security);
        // The descriptor was allocated by the conversion above.
        unsafe { LocalFree(descriptor) };
        created
    }

    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
        if name.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        name.push(0);
        Ok(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn a_data_url_is_written_under_the_working_folder_with_a_reference_to_it() {
        let work = tempfile::tempdir().unwrap();
        let staged = stage(work.path(), "notes.txt", "data:text/plain;base64,aGVsbG8=").unwrap();
        assert_eq!(staged.name, "notes.txt");
        assert_eq!(staged.ref_path, ".hermes/attachments/notes.txt");
        assert_eq!(
            staged.path,
            work.path().join(".hermes/attachments/notes.txt")
        );
        assert_eq!(fs::read(&staged.path).unwrap(), b"hello");

        // A media type parameter, any case, and bare base64 are accepted, as upstream.
        let staged = stage(
            work.path(),
            "b.txt",
            "DATA:text/plain;charset=utf-8;BASE64,aGk=",
        );
        assert_eq!(fs::read(staged.unwrap().path).unwrap(), b"hi");
        let staged = stage(work.path(), "c.txt", " aGk= ").unwrap();
        assert_eq!(fs::read(staged.path).unwrap(), b"hi");
    }

    #[test]
    fn a_taken_name_gets_a_number() {
        let work = tempfile::tempdir().unwrap();
        for (n, data) in ["YQ==", "Yg==", "Yw=="].into_iter().enumerate() {
            let staged = stage(work.path(), "notes.txt", data).unwrap();
            let want = ["notes.txt", "notes-2.txt", "notes-3.txt"][n];
            assert_eq!(staged.name, want);
        }
        let dir = work.path().join(".hermes/attachments");
        assert_eq!(fs::read(dir.join("notes.txt")).unwrap(), b"a");
        assert_eq!(fs::read(dir.join("notes-3.txt")).unwrap(), b"c");
    }

    #[test]
    fn a_long_payload_with_line_breaks_decodes_across_chunks() {
        let bytes: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let wrapped: Vec<&str> = encoded
            .as_bytes()
            .chunks(76)
            .map(|line| std::str::from_utf8(line).unwrap())
            .collect();
        let data_url = format!(
            "data:application/octet-stream;base64,{}",
            wrapped.join("\r\n")
        );
        assert!(data_url.len() > 3 * CHUNK);
        let work = tempfile::tempdir().unwrap();
        let staged = stage(work.path(), "blob.bin", &data_url).unwrap();
        assert_eq!(fs::read(staged.path).unwrap(), bytes);
    }

    #[test]
    fn invalid_payloads_are_refused_and_leave_no_file() {
        // Padding that ends a full chunk while more follows.
        let mut early_end = "A".repeat(CHUNK - 4);
        early_end.push_str("AA==AAAA");
        for data_url in [
            "data:text/plain,hello",
            "data:text/plain;base64",
            "data:;base64x,aGk=",
            "aGVsbG8",
            "aGk=aGk=",
            "aG!k",
            early_end.as_str(),
        ] {
            let work = tempfile::tempdir().unwrap();
            let refused = stage(work.path(), "x.txt", data_url);
            assert_eq!(refused.err().as_deref(), Some("invalid data_url payload"));
            assert!(files(&work.path().join(".hermes/attachments")).is_empty());
        }
        // Not a base64 data URL: refused before the folder is made.
        let work = tempfile::tempdir().unwrap();
        assert!(stage(work.path(), "x.txt", "data:text/plain,hi").is_err());
        assert!(files(work.path()).is_empty());
    }

    #[test]
    fn a_payload_over_the_decoded_limit_is_refused_before_anything_is_written() {
        // "hello!" is 6 bytes, with and without line breaks; "hello" with padding is 5.
        let work = tempfile::tempdir().unwrap();
        let at = stage_within(work.path(), "a.txt", "aGVs\nbG8h", 6).unwrap();
        assert_eq!(fs::read(at.path).unwrap(), b"hello!");
        let at = stage_within(work.path(), "b.txt", "aGVsbG8=", 5).unwrap();
        assert_eq!(fs::read(at.path).unwrap(), b"hello");

        let work = tempfile::tempdir().unwrap();
        for (payload, limit) in [("aGVs\nbG8h", 5), ("aGVsbG8=", 4)] {
            let refused = stage_within(work.path(), "c.txt", payload, limit);
            assert_eq!(
                refused.err(),
                Some(format!("attachment larger than {limit} bytes"))
            );
        }
        assert!(files(work.path()).is_empty(), "no folder was made");
        assert_eq!(MAX_ATTACHMENT_BYTES, 256 << 20);

        // The size is only estimated from a valid payload's length; a malformed one under the
        // limit is still refused when it is decoded, leaving no file.
        let refused = stage_within(work.path(), "d.txt", "aGVsbG8", 5);
        assert_eq!(refused.err().as_deref(), Some(INVALID));
        assert!(files(&work.path().join(".hermes/attachments")).is_empty());
    }

    #[test]
    fn names_keep_only_a_safe_final_component() {
        for (given, want) in [
            ("../../etc/passwd", "passwd"),
            ("C:\\Users\\me\\report.pdf", "report.pdf"),
            ("my notes.txt", "my_notes.txt"),
            ("a:b|c?.txt", "a_b_c_.txt"),
            ("line\nbreak", "line_break"),
            ("...", "attachment"),
            ("", "attachment"),
            ("dir/", "attachment"),
            (".env.", "env"),
            ("NUL.txt", "_NUL.txt"),
            ("com1", "_com1"),
            ("console.log", "console.log"),
            ("done!", "attachment"),
            ("f(x)", "f(x)"),
            ("f)", "attachment"),
        ] {
            assert_eq!(file_name(given), want, "{given:?}");
        }
    }

    #[test]
    fn a_file_in_place_of_a_folder_is_refused() {
        let work = tempfile::tempdir().unwrap();
        fs::write(work.path().join(".hermes"), "").unwrap();
        let refused = stage(work.path(), "x.txt", "aGk=").err().unwrap();
        assert!(refused.contains("is not a folder"), "{refused}");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_on_the_way_or_at_the_name_is_not_followed() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        for linked in [".hermes", ".hermes/attachments"] {
            let work = tempfile::tempdir().unwrap();
            let link = work.path().join(linked);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(outside.path(), &link).unwrap();
            let refused = stage(work.path(), "x.txt", "aGk=").err().unwrap();
            assert!(refused.contains("is not a folder"), "{linked}: {refused}");
            assert!(files(outside.path()).is_empty());
        }

        // A dangling link takes its name; its target is never created.
        let work = tempfile::tempdir().unwrap();
        let dir = work.path().join(".hermes/attachments");
        fs::create_dir_all(&dir).unwrap();
        symlink(outside.path().join("planted"), dir.join("x.txt")).unwrap();
        let staged = stage(work.path(), "x.txt", "aGk=").unwrap();
        assert_eq!(staged.name, "x-2.txt");
        assert!(files(outside.path()).is_empty());
    }

    #[test]
    fn each_image_kind_is_named_by_its_bytes() {
        use base64::Engine as _;
        let images = tempfile::tempdir().unwrap();
        let mut webp = b"RIFF0000WEBPVP8 ".to_vec();
        webp.push(1);
        let cases: [(&[u8], &str, &str); 5] = [
            (
                &[0x89, b'P', b'N', b'G', 13, 10, 26, 10, 1],
                "png",
                "image/png",
            ),
            (&[0xff, 0xd8, 0xff, 0xe0, 1], "jpg", "image/jpeg"),
            (b"GIF89a1", "gif", "image/gif"),
            (&webp, "webp", "image/webp"),
            (b"BM1234", "bmp", "image/bmp"),
        ];
        for (bytes, ext, mime) in cases {
            let payload = base64::engine::general_purpose::STANDARD.encode(bytes);
            let staged = stage_image(images.path(), &payload).unwrap();
            assert_eq!(staged.path.extension().unwrap(), ext);
            assert_eq!(staged.mime, mime);
            assert_eq!(fs::read(&staged.path).unwrap(), bytes);
        }
        // A data URL's type is ignored too: the bytes decide.
        let staged = stage_image(images.path(), "data:image/png;base64,R0lGODlhMQ==").unwrap();
        assert_eq!(staged.mime, "image/gif");
    }

    #[test]
    fn a_refused_image_leaves_no_file() {
        use base64::Engine as _;
        let images = tempfile::tempdir().unwrap();
        let dir = images.path().join("images");
        let text = base64::engine::general_purpose::STANDARD.encode("hello");
        assert_eq!(
            stage_image(&dir, &text).err(),
            Some(ImageError::Unsupported)
        );
        assert!(matches!(
            stage_image(&dir, "!!"),
            Err(ImageError::Invalid(_))
        ));
        assert!(matches!(
            stage_image(&dir, "data:image/png,x"),
            Err(ImageError::Invalid(_))
        ));
        assert_eq!(
            stage_image(&dir, "data:image/png;base64,").err(),
            Some(ImageError::Invalid("image is empty".into()))
        );
        // Over the limit by its length alone, so nothing is decoded or made.
        let large = "A".repeat((MAX_IMAGE_BYTES / 3 + 1) * 4);
        assert_eq!(stage_image(&dir, &large).err(), Some(ImageError::TooLarge));
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_staged_image_is_owner_only_in_an_existing_open_folder() {
        use std::os::unix::fs::PermissionsExt as _;
        let images = tempfile::tempdir().unwrap();
        fs::set_permissions(images.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let staged = stage_image(images.path(), "iVBORw0KGgoB").unwrap();
        let mode = fs::metadata(&staged.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(windows)]
    #[test]
    fn a_staged_image_is_owner_only_in_an_existing_open_folder() {
        let icacls = |path: &Path, grant: &[&str]| {
            let out = std::process::Command::new("icacls")
                .arg(path)
                .args(grant)
                .output()
                .unwrap();
            assert!(out.status.success(), "icacls {}", path.display());
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let images = tempfile::tempdir().unwrap();
        // Everyone (S-1-1-0) may read whatever the folder holds.
        icacls(images.path(), &["/grant", "*S-1-1-0:(OI)(CI)R"]);
        let plain = images.path().join("plain.txt");
        fs::write(&plain, "x").unwrap();
        assert!(
            icacls(&plain, &[]).contains("Everyone"),
            "the folder is open"
        );

        let staged = stage_image(images.path(), "iVBORw0KGgoB").unwrap();
        let acl = icacls(&staged.path, &[]);
        assert!(!acl.contains("Everyone") && !acl.contains("(I)"), "{acl}");
        assert_eq!(fs::read(&staged.path).unwrap(), b"\x89PNG\r\n\x1a\n\x01");
    }

    #[cfg(windows)]
    #[test]
    fn a_volume_that_keeps_no_permissions_is_refused() {
        use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
        let refused = owner_only::keeps_permissions(0).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Unsupported);
        assert!(owner_only::keeps_permissions(FILE_PERSISTENT_ACLS).is_ok());
        // The test folder's volume keeps them, so an image is staged there.
        let images = tempfile::tempdir().unwrap();
        assert!(owner_only::require_permissions(images.path()).is_ok());
        assert!(owner_only::require_permissions(Path::new(r"\\.\NUL")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_new_images_folder_is_owner_only() {
        let home = tempfile::tempdir().unwrap();
        let images = home.path().join("images");
        stage_image(&images, "iVBORw0KGgoB").unwrap();
        let out = std::process::Command::new("icacls")
            .arg(&images)
            .output()
            .unwrap();
        let acl = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && !acl.contains("(I)"), "{acl}");
    }

    #[cfg(windows)]
    #[test]
    fn owner_only_rejects_nul_and_duplicate_paths() {
        use std::os::windows::ffi::OsStringExt as _;
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("dup.txt");
        drop(owner_only::create_new(&existing).unwrap());
        assert_eq!(
            owner_only::create_new(&existing).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(
            owner_only::create_dir(dir.path()).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        let nul = PathBuf::from(std::ffi::OsString::from_wide(&[
            b'a' as u16,
            0,
            b'b' as u16,
        ]));
        assert_eq!(
            owner_only::create_new(&nul).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert!(owner_only::with_sddl("invalid", |_| Ok(())).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_images_folder_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let link = home.path().join("images");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let png = "iVBORw0KGgoB";
        assert!(matches!(stage_image(&link, png), Err(ImageError::Write(_))));
        assert!(files(outside.path()).is_empty());
    }

    #[test]
    fn write_failure_and_folder_error_paths() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.png");
        fs::write(&victim, b"x").unwrap();
        let full: &mut [u8] = &mut [];
        assert!(matches!(
            write_image_file(&victim, full, b"abc"),
            Err(ImageError::Write(_))
        ));
        assert!(!victim.exists());

        let missing = dir.path().join("missing");
        assert!(attachments_folder(&missing).is_err());
        assert!(create_new(&missing, "a.txt", false).is_err());
        let (noext, _) = create_new(dir.path(), "plain", false).unwrap();
        assert_eq!(noext.file_name().unwrap(), "plain");
        let (win_next, _) = create_new_with(dir.path(), "plain", false, true).unwrap();
        assert_eq!(win_next.file_name().unwrap(), "plain-2");
    }
}
