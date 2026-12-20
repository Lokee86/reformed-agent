//! Low-level symlink-safe metadata, path formatting, and bounded-read primitives
//! for the static plugin security scanner.

use std::borrow::Cow;
use std::fs::{Metadata, OpenOptions};
use std::io::Read;
use std::path::Path;

/// Default inclusive per-file (1 MiB) and aggregate (16 MiB) byte limits.
pub(super) const DEFAULT_SCAN_LIMITS: ScanLimits = ScanLimits {
    max_file_bytes: 1024 * 1024,
    max_total_bytes: 16 * 1024 * 1024,
};

#[derive(Debug, Clone, Copy)]
pub(super) struct ScanLimits {
    pub(super) max_file_bytes: u64,
    pub(super) max_total_bytes: u64,
}

#[derive(Debug, Default)]
pub(super) struct ScanBudget {
    pub(super) used_bytes: u64,
    pub(super) overflowed: bool,
}

#[derive(Debug, Default)]
pub(super) struct ScanOutcome {
    pub(super) warnings: Vec<String>,
    pub(super) hard_block: bool,
}

#[derive(Debug)]
enum ReadBoundedStatus {
    Complete(Vec<u8>),
    FileTooLarge {
        bytes_read: u64,
    },
    TotalBudgetExceeded {
        bytes_read: u64,
    },
    IoError {
        bytes_read: u64,
        err: std::io::Error,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryKind {
    LinkOrReparse,
    Dir,
    RegularFile(u64),
    Other,
}

pub(super) struct ScanState {
    pub(super) limits: ScanLimits,
    pub(super) budget: ScanBudget,
    pub(super) outcome: ScanOutcome,
}

impl ScanState {
    pub(super) fn new(limits: ScanLimits) -> Self {
        Self {
            limits,
            budget: ScanBudget::default(),
            outcome: ScanOutcome::default(),
        }
    }

    pub(super) fn finish(mut self) -> (Vec<String>, bool) {
        self.outcome.warnings.sort();
        self.outcome.warnings.dedup();
        (self.outcome.warnings, self.outcome.hard_block)
    }
}

pub(super) fn classify_metadata(meta: &Metadata) -> EntryKind {
    if crate::source_tree::is_symlink_or_reparse(meta) {
        EntryKind::LinkOrReparse
    } else if meta.file_type().is_dir() {
        EntryKind::Dir
    } else if meta.file_type().is_file() {
        EntryKind::RegularFile(meta.len())
    } else {
        EntryKind::Other
    }
}

#[derive(Debug, Clone)]
pub(super) struct ManifestIdentity {
    kind: EntryKind,
    #[cfg(unix)]
    dev_ino: (u64, u64),
    #[cfg(windows)]
    path: std::path::PathBuf,
    #[cfg(windows)]
    win_meta: (u32, u64, u64, u64),
}

impl ManifestIdentity {
    pub(super) fn from_entry(path: &Path, meta: &Metadata) -> Self {
        let _ = path;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                kind: classify_metadata(meta),
                dev_ino: (meta.dev(), meta.ino()),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            Self {
                kind: classify_metadata(meta),
                path: path.to_path_buf(),
                win_meta: (
                    meta.file_attributes(),
                    meta.creation_time(),
                    meta.last_write_time(),
                    meta.file_size(),
                ),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self {
                kind: classify_metadata(meta),
            }
        }
    }

    pub(super) fn matches_entry(
        &self,
        entry_path: &Path,
        entry_meta: &Metadata,
        had_dir_error: bool,
    ) -> bool {
        let name = entry_path.file_name();
        if name.is_some_and(|n| n == "plugin.yaml") {
            return true;
        }
        if !name
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("plugin.yaml"))
        {
            return false;
        }
        if classify_metadata(entry_meta) != self.kind {
            return false;
        }
        self.matches_same_kind(entry_path, entry_meta, had_dir_error)
    }

    fn matches_same_kind(
        &self,
        entry_path: &Path,
        entry_meta: &Metadata,
        had_dir_error: bool,
    ) -> bool {
        let _ = (entry_path, entry_meta, had_dir_error);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            self.dev_ino == (entry_meta.dev(), entry_meta.ino())
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if matches!(self.kind, EntryKind::Dir | EntryKind::RegularFile(_)) {
                matches!(
                    (
                        std::fs::canonicalize(&self.path),
                        std::fs::canonicalize(entry_path)
                    ),
                    (Ok(a), Ok(b)) if a == b
                )
            } else {
                !had_dir_error
                    && self.win_meta
                        == (
                            entry_meta.file_attributes(),
                            entry_meta.creation_time(),
                            entry_meta.last_write_time(),
                            entry_meta.file_size(),
                        )
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }
}

fn encode_os_str(os: &std::ffi::OsStr, out: &mut String) {
    #[cfg(unix)]
    {
        use std::fmt::Write as _;
        use std::os::unix::ffi::OsStrExt;
        for chunk in os.as_bytes().utf8_chunks() {
            for ch in chunk.valid().chars() {
                if ch == '%' {
                    out.push_str("%25");
                } else {
                    out.push(ch);
                }
            }
            for &byte in chunk.invalid() {
                let _ = write!(out, "%{byte:02x}");
            }
        }
    }
    #[cfg(windows)]
    {
        use std::fmt::Write as _;
        use std::os::windows::ffi::OsStrExt;
        for decoded in std::char::decode_utf16(os.encode_wide()) {
            match decoded {
                Ok('%') => out.push_str("%25"),
                Ok(ch) => out.push(ch),
                Err(err) => {
                    let _ = write!(out, "%u{:04x}", err.unpaired_surrogate());
                }
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        for ch in os.to_string_lossy().chars() {
            if ch == '%' {
                out.push_str("%25");
            } else {
                out.push(ch);
            }
        }
    }
}

pub(super) fn rel_display(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut out = String::new();
    for (idx, comp) in rel.components().enumerate() {
        if idx > 0 {
            out.push(std::path::MAIN_SEPARATOR);
        }
        encode_os_str(comp.as_os_str(), &mut out);
    }
    out
}

pub(super) fn check_opened_regular(meta: &Metadata) -> std::io::Result<()> {
    if crate::source_tree::is_symlink_or_reparse(meta) || !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(())
}

fn open_regular_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    check_opened_regular(&file.metadata()?)?;
    Ok(file)
}

fn read_bounded(reader: &mut impl Read, max_file_bytes: u64, remaining: u64) -> ReadBoundedStatus {
    let cap = max_file_bytes.min(remaining);
    let mut limited = reader.take(cap.saturating_add(1));
    let mut buf = Vec::new();
    if let Err(err) = limited.read_to_end(&mut buf) {
        return ReadBoundedStatus::IoError {
            bytes_read: buf.len() as u64,
            err,
        };
    }
    let bytes_read = buf.len() as u64;
    if bytes_read > remaining {
        ReadBoundedStatus::TotalBudgetExceeded { bytes_read }
    } else if bytes_read > max_file_bytes {
        ReadBoundedStatus::FileTooLarge { bytes_read }
    } else {
        ReadBoundedStatus::Complete(buf)
    }
}

pub(super) fn read_stream_with_budget(
    rel: &str,
    reader: &mut impl Read,
    state: &mut ScanState,
) -> Option<Vec<u8>> {
    let remaining = state
        .limits
        .max_total_bytes
        .saturating_sub(state.budget.used_bytes);
    match read_bounded(reader, state.limits.max_file_bytes, remaining) {
        ReadBoundedStatus::Complete(bytes) => {
            state.budget.used_bytes = state.budget.used_bytes.saturating_add(bytes.len() as u64);
            Some(bytes)
        }
        ReadBoundedStatus::FileTooLarge { bytes_read } => {
            state.budget.used_bytes = state.budget.used_bytes.saturating_add(bytes_read);
            state.outcome.warnings.push(format!(
                "{rel}: skipped file exceeding {} byte limit (read >{} bytes)",
                state.limits.max_file_bytes, state.limits.max_file_bytes
            ));
            None
        }
        ReadBoundedStatus::TotalBudgetExceeded { bytes_read } => {
            state.budget.used_bytes = state.budget.used_bytes.saturating_add(bytes_read);
            state.budget.overflowed = true;
            state.outcome.warnings.push(format!(
                "{rel}: scan stopped — aggregate {} byte limit exceeded",
                state.limits.max_total_bytes
            ));
            None
        }
        ReadBoundedStatus::IoError { bytes_read, err } => {
            state.budget.used_bytes = state.budget.used_bytes.saturating_add(bytes_read);
            state
                .outcome
                .warnings
                .push(format!("{rel}: read error ({err})"));
            None
        }
    }
}

pub(super) fn read_file_checked(
    rel: &str,
    path: &Path,
    meta_len: u64,
    state: &mut ScanState,
) -> Option<Vec<u8>> {
    if meta_len > state.limits.max_file_bytes {
        state.outcome.warnings.push(format!(
            "{rel}: skipped file exceeding {} byte limit ({meta_len} bytes)",
            state.limits.max_file_bytes
        ));
        return None;
    }
    let remaining = state
        .limits
        .max_total_bytes
        .saturating_sub(state.budget.used_bytes);
    if meta_len > remaining {
        state.budget.overflowed = true;
        state.outcome.warnings.push(format!(
            "{rel}: scan stopped — aggregate {} byte limit exceeded",
            state.limits.max_total_bytes
        ));
        return None;
    }
    let mut file = match open_regular_nofollow(path) {
        Ok(file) => file,
        Err(err) => {
            state
                .outcome
                .warnings
                .push(format!("{rel}: read error ({err})"));
            return None;
        }
    };
    read_stream_with_budget(rel, &mut file, state)
}

pub(super) fn decode_bounded_text<'a>(
    rel: &str,
    bytes: &'a [u8],
    warnings: &mut Vec<String>,
) -> Cow<'a, str> {
    let has_nul = bytes.contains(&0);
    let (text, invalid_utf8) = match std::str::from_utf8(bytes) {
        Ok(valid) => (Cow::Borrowed(valid), false),
        Err(_) => (String::from_utf8_lossy(bytes), true),
    };
    if invalid_utf8 || has_nul {
        warnings.push(format!(
            "{rel}: contains binary or non-UTF-8 bytes (scanned lossily)"
        ));
    }
    text
}
