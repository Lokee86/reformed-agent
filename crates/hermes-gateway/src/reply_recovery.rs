//! Replies a gateway restart would otherwise lose.
//!
//! Before a turn runs, the gateway writes one record per turn under
//! `<hermes home>/gateway/pending-replies/`; when the agent answers and the
//! gateway begins its reply send, the record saves the reply and reserves the
//! first send attempt; once sent, the record goes. A turn that fails deletes
//! its record: the user already gets the error notice. At start, before any
//! adapter routes a turn, the gateway takes over the records stopped processes
//! left by moving them into `recovering/`, serialised against record creation
//! so turns of this process never overwrite them. It then handles each: a
//! stored reply is sent, and a turn that never answered gets one notice asking
//! the user to send the message again. The turn is not run again, as that could
//! repeat its tool calls (commands, file writes, messages).
//!
//! Each send attempt is recorded under a cross-process lock before the send is
//! made (starting with the live turn's own send; crashes after recording an
//! attempt consume that attempt). Failed recovery sends are retried in the same
//! process, and a record is dropped once [`MAX_SEND_ATTEMPTS`] attempts have
//! been recorded. Delivery is at least once, never exactly once: a process that
//! stops after a send but before the record is deleted sends it again on the
//! next start within the cap. None is lost short of the cap.
//!
//! On Unix the records, lock file, and their folders are created private and
//! fail closed on permission errors (`0o700` dirs, `0o600` files). Elsewhere
//! they take the permissions the folder inherits (on Windows, the user
//! profile's by default).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Recorded send attempts for one record before it is dropped.
pub const MAX_SEND_ATTEMPTS: u32 = 3;

/// Result of reserving one recovery send attempt for a taken-over record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// Attempt reserved on disk; caller may send now.
    Reserved,
    /// Record already reached [`MAX_SEND_ATTEMPTS`] and was removed.
    Exhausted,
    /// Record was already removed, unreadable, or a symlink.
    Missing,
    /// Locking or persisting the attempt count failed; record stays on disk.
    WriteFailed,
}

/// Summary of one [`take_over_report`] pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TakeOverReport {
    pub moved: usize,
    pub unmovable_stopped: bool,
}

/// What a user gets for a turn the restart cut off before it answered.
pub const INTERRUPTED_NOTICE: &str = "The gateway restarted before it answered your last \
     message, so nothing was done with it after that point. Send it again to retry.";

/// Heads a reply sent after the restart.
pub const RECOVERED_REPLY_HEADING: &str = "Reply recovered after a gateway restart:";

static TURN_COUNTER: AtomicU64 = AtomicU64::new(0);
static TMP_NONCE: AtomicU64 = AtomicU64::new(0);

/// The folder records live in, under a Hermes home.
pub fn records_dir(hermes_home: &Path) -> PathBuf {
    hermes_home.join("gateway").join("pending-replies")
}

/// One turn in flight, or answered and not yet sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingReply {
    pub session_key: String,
    pub platform: String,
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// The process that wrote the record; a running gateway leaves its own
    /// records to the turns that own them.
    pub process: String,
    /// The agent's reply, once it answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    /// Recorded send attempts made from this record.
    #[serde(default)]
    pub attempts: u32,
}

impl PendingReply {
    /// The text a restart sends for this record.
    pub fn recovery_text(&self) -> String {
        match &self.reply {
            Some(reply) => format!("{RECOVERED_REPLY_HEADING}\n\n{reply}"),
            None => INTERRUPTED_NOTICE.to_string(),
        }
    }
}

/// This process, as records name it.
pub fn this_process() -> String {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        format!("{}-{nanos}", std::process::id())
    })
    .clone()
}

/// First 16 SHA-256 bytes of `session_key` encoded as 32 lowercase hex digits.
pub fn session_key_prefix(session_key: &str) -> String {
    let digest = Sha256::digest(session_key.as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn turn_record_path(dir: &Path, session_key: &str) -> PathBuf {
    let session = session_key_prefix(session_key);
    let writer: String = this_process()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let seq = TURN_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{session}-{writer}-{seq}.json"))
}

/// Where a start moves the records earlier processes left, so turns of this
/// process never write over them.
pub fn recovering_dir(dir: &Path) -> PathBuf {
    dir.join("recovering")
}

fn set_unix_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn private_dir_with(dir: &Path, chmod: fn(&Path, u32) -> std::io::Result<()>) -> bool {
    private_dir_with_create(dir, chmod, create_private_dir)
}

fn private_dir_with_create(
    dir: &Path,
    chmod: fn(&Path, u32) -> std::io::Result<()>,
    create_dir: fn(&Path) -> std::io::Result<()>,
) -> bool {
    if let Err(e) = std::fs::symlink_metadata(dir) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::debug!(error = %e, "pending reply dir stat failed");
            return false;
        }
        if let Some(parent) = dir.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                tracing::debug!(error = %e, "pending reply parent create failed");
                return false;
            }
        }
        if let Err(e) = create_dir(dir) {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                tracing::debug!(error = %e, "pending reply dir create failed");
                return false;
            }
        }
    }
    if !is_real_dir(dir) {
        tracing::debug!(path = %dir.display(), "pending reply dir is not a directory");
        return false;
    }
    if let Err(e) = chmod(dir, 0o700) {
        tracing::warn!(error = %e, path = %dir.display(), "pending reply dir chmod failed");
        return false;
    }
    true
}

fn lock_path(dir: &Path) -> PathBuf {
    dir.join(".lock")
}

fn lock_dir_with(
    dir: &Path,
    chmod: fn(&Path, u32) -> std::io::Result<()>,
    lock: fn(&std::fs::File) -> std::io::Result<()>,
) -> Option<std::fs::File> {
    if !private_dir_with(dir, chmod) {
        return None;
    }
    let path = lock_path(dir);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            tracing::warn!(path = %path.display(), "refusing non-regular pending reply lock");
            return None;
        }
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "pending reply lock stat failed");
            return None;
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = match options.open(&path) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "pending reply lock open failed");
            return None;
        }
    };
    if let Err(e) = chmod(&path, 0o600) {
        tracing::warn!(error = %e, path = %path.display(), "pending reply lock chmod failed");
        return None;
    }
    if let Err(e) = lock(&file) {
        tracing::warn!(error = %e, path = %path.display(), "pending reply lock failed");
        return None;
    }
    Some(file)
}

fn lock_dir(dir: &Path) -> Option<std::fs::File> {
    lock_dir_with(dir, set_unix_mode, std::fs::File::lock)
}

/// Write `record` to `path` whole or not at all; owner-only and fail-closed on Unix.
fn write_at_with(
    path: &Path,
    record: &PendingReply,
    chmod: fn(&Path, u32) -> std::io::Result<()>,
) -> bool {
    write_at_with_nonce(path, record, chmod, &TMP_NONCE)
}

fn write_at_with_nonce(
    path: &Path,
    record: &PendingReply,
    chmod: fn(&Path, u32) -> std::io::Result<()>,
    nonce_src: &AtomicU64,
) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if !private_dir_with(parent, chmod) {
        return false;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.is_file() {
            tracing::warn!(path = %path.display(), "refusing to overwrite non-regular pending reply");
            return false;
        }
    }
    let body = serde_json::to_vec_pretty(record).expect("PendingReply serialization is infallible");
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("record");
    let mut opened = None;
    for _ in 0..16 {
        let nonce = nonce_src.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.tmp.{}.{nonce}", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => {
                opened = Some((candidate, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                tracing::warn!(error = %e, path = %candidate.display(), "pending reply temp open failed");
                return false;
            }
        }
    }
    let Some((tmp_path, mut file)) = opened else {
        return false;
    };
    let result = (|| -> std::io::Result<()> {
        chmod(&tmp_path, 0o600)?;
        use std::io::Write;
        file.write_all(&body)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(e) = result {
        tracing::warn!(error = %e, path = %path.display(), "pending reply write failed");
        let _ = std::fs::remove_file(&tmp_path);
        return false;
    }
    true
}

/// Write `record` as its turn in flight. Returns its path, or `None` when it
/// could not be written.
pub fn write(dir: &Path, record: &PendingReply) -> Option<PathBuf> {
    let _lock = lock_dir(dir)?;
    let path = turn_record_path(dir, &record.session_key);
    write_at_with(&path, record, set_unix_mode).then_some(path)
}

/// Keep `reply` and reserve the live turn's first send attempt on this
/// process's record at `path`. Returns true if the attempt was recorded; on
/// failure the existing record is left on disk.
pub fn begin_send(dir: &Path, path: &Path, reply: &str) -> bool {
    begin_send_with(dir, path, reply, set_unix_mode)
}

fn begin_send_with(
    dir: &Path,
    path: &Path,
    reply: &str,
    chmod: fn(&Path, u32) -> std::io::Result<()>,
) -> bool {
    let Some(_lock) = lock_dir_with(dir, chmod, std::fs::File::lock) else {
        return false;
    };
    let Some(mut record) = read(path) else {
        return false;
    };
    if record.process != this_process() || record.attempts >= MAX_SEND_ATTEMPTS {
        return false;
    }
    record.reply = Some(reply.to_string());
    record.attempts += 1;
    write_at_with(path, &record, chmod)
}

/// The turn's reply was sent, or the turn failed: drop this process's record.
pub fn finish(dir: &Path, path: &Path) {
    let Some(_lock) = lock_dir(dir) else {
        return;
    };
    if read(path).is_some_and(|r| r.process == this_process()) {
        let _ = std::fs::remove_file(path);
    }
}

/// Drop a taken-over record after its reply has been delivered.
pub fn mark_delivered(dir: &Path, path: &Path) {
    let Some(_lock) = lock_dir(dir) else {
        return;
    };
    let _ = std::fs::remove_file(path);
}

/// The record at `path`. One that does not parse is deleted, so its text
/// does not stay on disk. Symlinks and non-regular files are refused.
fn read(path: &Path) -> Option<PendingReply> {
    if !is_regular_file(path) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    match serde_json::from_slice(&bytes) {
        Ok(record) => Some(record),
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "deleting an unreadable pending reply");
            let _ = std::fs::remove_file(path);
            None
        }
    }
}

fn json_files(dir: &Path) -> Vec<PathBuf> {
    if !is_real_dir(dir) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_regular_file(p) && p.extension().is_some_and(|x| x == "json"))
        .collect()
}

/// The process id a record's writer had.
fn writer_pid(record: &PendingReply) -> Option<u32> {
    record.process.split('-').next()?.parse().ok()
}

/// When the record's writer started.
fn writer_started(record: &PendingReply) -> Option<std::time::SystemTime> {
    let nanos: u64 = record.process.split_once('-')?.1.parse().ok()?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(nanos))
}

/// When this host booted (Linux: `btime` in `/proc/stat`; macOS:
/// `kern.boottime`); `None` elsewhere.
#[cfg(target_os = "macos")]
pub fn boot_time() -> Option<std::time::SystemTime> {
    let mut booted = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut len = std::mem::size_of::<libc::timeval>();
    let mut name = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    // SAFETY: `name` is a 2-level sysctl name, and `booted` with `len` is a
    // writable buffer of the size the kernel is told; no new value is set.
    let rc = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            2,
            std::ptr::addr_of_mut!(booted).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    decode_macos_boottime(rc, len, booted)
}

#[cfg(target_os = "macos")]
fn decode_macos_boottime(
    rc: libc::c_int,
    len: usize,
    booted: libc::timeval,
) -> Option<std::time::SystemTime> {
    if rc != 0 || len != std::mem::size_of::<libc::timeval>() {
        return None;
    }
    let secs = u64::try_from(booted.tv_sec).ok().filter(|s| *s > 0)?;
    let micros = u64::try_from(booted.tv_usec).ok()?;
    Some(
        std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(secs)
            + std::time::Duration::from_micros(micros),
    )
}

/// When this host booted (Linux: `btime` in `/proc/stat`; macOS:
/// `kern.boottime`); `None` elsewhere.
#[cfg(not(target_os = "macos"))]
pub fn boot_time() -> Option<std::time::SystemTime> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let secs: u64 = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
}

/// At start, before any turn runs: move each record a stopped process left
/// into [`recovering_dir`]. Records this process wrote, and records whose
/// writer `process_alive` says is still running (another gateway, or an old
/// one still finishing a turn), stay. A writer that started before this
/// host booted has stopped, whatever process its pid now names. Returns
/// the number moved.
pub fn take_over(dir: &Path, process_alive: fn(u32) -> bool) -> usize {
    take_over_report(dir, process_alive).moved
}

/// Move stopped-process records into [`recovering_dir`], reporting both the
/// moved count and whether any stopped record or lock error prevented recovery.
pub fn take_over_report(dir: &Path, process_alive: fn(u32) -> bool) -> TakeOverReport {
    take_over_since_with_hook(dir, process_alive, boot_time(), || {})
}

fn take_over_since_with_hook(
    dir: &Path,
    process_alive: fn(u32) -> bool,
    booted_at: Option<std::time::SystemTime>,
    mut before_move: impl FnMut(),
) -> TakeOverReport {
    let Some(_lock) = lock_dir(dir) else {
        return TakeOverReport {
            moved: 0,
            unmovable_stopped: true,
        };
    };
    let me = this_process();
    let to = recovering_dir(dir);
    let mut moved = 0;
    let mut unmovable_stopped = false;
    let files = json_files(dir);
    before_move();
    for path in files {
        let Some(record) = read(&path) else {
            continue;
        };
        if record.process == me {
            continue;
        }
        // A writer with this process's id ran before it (a container's pid 1).
        let before_boot = booted_at
            .zip(writer_started(&record))
            .is_some_and(|(boot, started)| started < boot);
        if !before_boot
            && writer_pid(&record)
                .is_some_and(|pid| pid != std::process::id() && process_alive(pid))
        {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let writer: String = record
            .process
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        if !private_dir_with(&to, set_unix_mode) {
            return TakeOverReport {
                moved,
                unmovable_stopped: true,
            };
        }
        match std::fs::rename(&path, to.join(format!("{stem}-{writer}.json"))) {
            Ok(()) => moved += 1,
            Err(e) => {
                tracing::warn!(error = %e, "pending reply not taken over");
                unmovable_stopped = true;
            }
        }
    }
    TakeOverReport {
        moved,
        unmovable_stopped,
    }
}

fn recovering_unlocked(dir: &Path) -> Vec<(PathBuf, PendingReply)> {
    let mut records: Vec<(PathBuf, PendingReply)> = json_files(&recovering_dir(dir))
        .into_iter()
        .filter_map(|path| read(&path).map(|record| (path, record)))
        .collect();
    records.sort_by(|a, b| {
        a.1.session_key
            .cmp(&b.1.session_key)
            .then_with(|| a.0.cmp(&b.0))
    });
    records
}

/// Records taken over and not yet sent, by session key and path.
pub fn recovering(dir: &Path) -> Vec<(PathBuf, PendingReply)> {
    let Some(_lock) = lock_dir(dir) else {
        return Vec::new();
    };
    recovering_unlocked(dir)
}

fn held_for_others_unlocked(dir: &Path) -> usize {
    let me = this_process();
    json_files(dir)
        .iter()
        .filter_map(|path| read(path))
        .filter(|record| record.process != me)
        .count()
}

/// Number of records waiting in `recovering/` plus records held for other
/// writers when `recovering/` can be used.
pub fn pending_count(dir: &Path) -> usize {
    let Some(_lock) = lock_dir(dir) else {
        return 0;
    };
    let in_recovering = recovering_unlocked(dir).len();
    let held = held_for_others_unlocked(dir);
    let can_take_over = if held > 0 {
        private_dir_with(&recovering_dir(dir), set_unix_mode)
    } else {
        true
    };
    in_recovering + if can_take_over { held } else { 0 }
}

fn count_attempt_with(
    dir: &Path,
    path: &Path,
    record: &mut PendingReply,
    chmod: fn(&Path, u32) -> std::io::Result<()>,
) -> AttemptOutcome {
    let Some(_lock) = lock_dir_with(dir, chmod, std::fs::File::lock) else {
        return AttemptOutcome::WriteFailed;
    };
    let Some(mut current) = read(path) else {
        return AttemptOutcome::Missing;
    };
    if current.attempts >= MAX_SEND_ATTEMPTS {
        let _ = std::fs::remove_file(path);
        *record = current;
        return AttemptOutcome::Exhausted;
    }
    current.attempts += 1;
    if !write_at_with(path, &current, chmod) {
        return AttemptOutcome::WriteFailed;
    }
    *record = current;
    AttemptOutcome::Reserved
}

/// Count a send attempt of the taken-over `record` at `path` under the
/// cross-process lock before the send is made. Re-reads from disk so stale
/// snapshots never overshoot [`MAX_SEND_ATTEMPTS`].
pub fn count_attempt(dir: &Path, path: &Path, record: &mut PendingReply) -> AttemptOutcome {
    count_attempt_with(dir, path, record, set_unix_mode)
}

fn canonical_json_prefix(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".json")?;
    let bytes = stem.as_bytes();
    if bytes.len() <= 33 || bytes[32] != b'-' {
        return None;
    }
    bytes[..32]
        .iter()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        .then_some(&stem[..32])
}

#[derive(Clone, Copy)]
struct RecoveryTarget<'a> {
    prefix: &'a str,
    session_key: &'a str,
}

fn inspect_pinned_entry(
    dir: &hermes_config::pinned_dir::PinnedDir,
    entry: &hermes_config::pinned_dir::PinnedDirEntry,
    target: RecoveryTarget<'_>,
    is_root: bool,
) -> bool {
    use hermes_config::pinned_dir::PinnedEntryKind;

    let Some(name) = entry.name.to_str() else {
        return true;
    };
    if is_root && name == ".lock" {
        return entry.kind != PinnedEntryKind::RegularFile;
    }
    if is_root && name == "recovering" {
        return false;
    }
    if entry.kind != PinnedEntryKind::RegularFile {
        return true;
    }
    let Some(file_prefix) = canonical_json_prefix(name) else {
        return true;
    };
    if file_prefix == target.prefix {
        return true;
    }
    dir.read_regular_file(name)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<PendingReply>(&bytes).ok())
        .is_none_or(|record| record.session_key == target.session_key)
}

fn scan_pinned_dir(
    dir: &hermes_config::pinned_dir::PinnedDir,
    target: RecoveryTarget<'_>,
    is_root: bool,
    list: fn(
        &hermes_config::pinned_dir::PinnedDir,
    ) -> std::io::Result<Vec<hermes_config::pinned_dir::PinnedDirEntry>>,
) -> bool {
    let Ok(entries) = list(dir) else {
        return true;
    };
    entries
        .iter()
        .any(|entry| inspect_pinned_entry(dir, entry, target, is_root))
}

fn list_pinned_entries(
    dir: &hermes_config::pinned_dir::PinnedDir,
) -> std::io::Result<Vec<hermes_config::pinned_dir::PinnedDirEntry>> {
    dir.list_entries()
}

fn lock_existing_pinned_dir(
    dir: &hermes_config::pinned_dir::PinnedDir,
) -> std::io::Result<Option<std::fs::File>> {
    dir.lock_existing_regular_file(".lock")
}

/// Non-destructively report whether `dir` (root or `recovering/`) may hold an
/// unresolved reply-recovery record for `session_key`.
///
/// Read-only and handle-pinned: never creates directories, never calls `chmod`,
/// treats a missing root or missing `recovering/` directory as clear, opens
/// `.lock`, `recovering/`, and candidate `.json` files strictly relative to the
/// pinned directory handle without following symlinks/reparse points, never
/// deletes or mutates corrupt/ambiguous files, and fails closed (`true`) on
/// ambiguous records, unsafe paths, lock failure, or enumeration failure.
///
/// Single-writer session ownership: in-process turns are fenced by the session
/// permit, but releasing the lock after this inspection cannot exclude later
/// writes from an independent external process.
pub fn has_pending_for_session(dir: &Path, session_key: &str) -> bool {
    has_pending_for_session_with(
        dir,
        session_key,
        lock_existing_pinned_dir,
        list_pinned_entries,
    )
}

pub(crate) fn has_pending_for_session_with(
    dir: &Path,
    session_key: &str,
    acquire_lock: fn(
        &hermes_config::pinned_dir::PinnedDir,
    ) -> std::io::Result<Option<std::fs::File>>,
    list: fn(
        &hermes_config::pinned_dir::PinnedDir,
    ) -> std::io::Result<Vec<hermes_config::pinned_dir::PinnedDirEntry>>,
) -> bool {
    let root = match hermes_config::pinned_dir::PinnedDir::open_existing(dir) {
        Ok(Some(root)) => root,
        Ok(None) => return false,
        Err(_) => return true,
    };
    let Ok(_lock) = acquire_lock(&root) else {
        return true;
    };
    let prefix = session_key_prefix(session_key);
    let target = RecoveryTarget {
        prefix: &prefix,
        session_key,
    };
    if scan_pinned_dir(&root, target, true, list) {
        return true;
    }
    match root.open_child_dir("recovering") {
        Ok(None) => false,
        Ok(Some(rec)) => scan_pinned_dir(&rec, target, false, list),
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests;
