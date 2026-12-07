//! What a read answer says about a file: its MIME type and its ETag.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::fs::Stat;
use sha2::{Digest, Sha256};

const MIME_TYPES: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("svg", "image/svg+xml"),
    ("bmp", "image/bmp"),
    ("ico", "image/vnd.microsoft.icon"),
    ("avif", "image/avif"),
    ("heic", "image/heic"),
    ("pdf", "application/pdf"),
    ("json", "application/json"),
    ("txt", "text/plain"),
    ("log", "text/plain"),
    ("md", "text/markdown"),
    ("csv", "text/csv"),
    ("html", "text/html"),
    ("htm", "text/html"),
    ("css", "text/css"),
    ("js", "text/javascript"),
    ("mjs", "text/javascript"),
    ("mp3", "audio/mpeg"),
    ("wav", "audio/wav"),
    ("ogg", "audio/ogg"),
    ("mp4", "video/mp4"),
    ("webm", "video/webm"),
];

pub(crate) fn mime_type(path: &Path) -> &'static str {
    let Some(ext) = path.extension().and_then(OsStr::to_str) else {
        return "application/octet-stream";
    };
    MIME_TYPES
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(ext))
        .map_or("application/octet-stream", |(_, mime)| *mime)
}

/// The change validator `fs/stat` answers and `read-data-url`'s ETag carries. The ctime catches a
/// same-size rewrite whose mtime was put back: no call sets it, and each write or mtime change
/// moves it to the kernel's clock. Its limit is the filesystem's timestamp granule (one clock tick
/// on Linux before multigrain timestamps, a second on HFS+ or ext4 with small inodes): an in-place
/// same-size rewrite in the same granule as the last change keeps the stamp, as with any stat key.
pub(crate) fn stamp(path: &Path, st: &Stat) -> String {
    let mut hash = Sha256::new();
    hash.update(path.as_os_str().as_bytes());
    hash.update(format!(
        "\0{}\0{}\0{}\0{}.{}\0{}.{}",
        st.st_dev,
        st.st_ino,
        st.st_size,
        st.st_mtime,
        st.st_mtime_nsec,
        st.st_ctime,
        st.st_ctime_nsec
    ));
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    hex[..32].to_owned()
}

pub(crate) fn etag(path: &Path, st: &Stat) -> String {
    format!("W/\"{}\"", stamp(path, st))
}
