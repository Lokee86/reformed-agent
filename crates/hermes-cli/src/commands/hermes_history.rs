use std::collections::HashSet;
use std::fs::{self, File, FileTimes};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use hermes_agent::session_persistence::{ImportedSession, SessionImport, SessionPersistence};
use hermes_core::{AgentError, FunctionCall, Message, MessageRole, ToolCall};
use serde::Deserialize;
use serde_json::{json, Value};

const MAX_RECORD_BYTES: u64 = 64 * 1024 * 1024;

/// Counts for an import of Hermes JSONL conversation snapshots.
#[derive(Debug, Default)]
pub struct HermesHistorySummary {
    pub sessions: usize,
    pub messages: usize,
    pub excluded_rows: usize,
}

#[derive(Deserialize)]
pub(crate) struct ExportSession {
    id: String,
    started_at: f64,
    ended_at: Option<f64>,
    end_reason: Option<String>,
    last_activity_at: Option<f64>,
    parent_session_id: Option<String>,
    title: Option<String>,
    model: Option<String>,
    model_config: Option<String>,
    source: Option<String>,
    system_prompt: Option<String>,
    messages: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ExportToolCall {
    Nested {
        id: String,
        function: FunctionCall,
        extra_content: Option<Value>,
    },
    Flat(ToolCall),
}

impl From<ExportToolCall> for ToolCall {
    fn from(value: ExportToolCall) -> Self {
        match value {
            ExportToolCall::Nested {
                id,
                function,
                extra_content,
            } => Self {
                id,
                function,
                extra_content,
            },
            ExportToolCall::Flat(call) => call,
        }
    }
}

pub(crate) fn safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        && !id.eq_ignore_ascii_case("latest")
        && !windows_device_name(id)
}

fn windows_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_lowercase();
    matches!(
        stem.as_str(),
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
    ) || stem
        .strip_prefix("com")
        .or_else(|| stem.strip_prefix("lpt"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

/// Hermes trusts epoch times up to early 2103; later ones are corrupt rows.
const EPOCH_MAX: f64 = 4_200_000_000.0;

fn epoch(seconds: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|_| seconds <= EPOCH_MAX)
}

fn epoch_time(seconds: f64) -> Option<SystemTime> {
    SystemTime::UNIX_EPOCH.checked_add(epoch(seconds)?)
}

fn epoch_text(seconds: f64) -> Option<String> {
    let elapsed = epoch(seconds)?;
    jiff::Timestamp::new(
        i64::try_from(elapsed.as_secs()).ok()?,
        i32::try_from(elapsed.subsec_nanos()).ok()?,
    )
    .ok()
    .map(hermes_core::time::rfc3339)
}

fn convert_message(mut row: Value) -> Result<Option<Message>, &'static str> {
    match row.get("active") {
        Some(Value::Bool(false)) => return Ok(None),
        Some(Value::Number(active)) if active.as_i64() == Some(0) => return Ok(None),
        None | Some(Value::Null | Value::Bool(true)) => {}
        Some(Value::Number(active)) if active.as_i64() == Some(1) => {}
        _ => return Err("invalid active flag"),
    }
    if row.get("role").and_then(Value::as_str) == Some("session_meta") {
        return Ok(None);
    }
    let fields = row.as_object_mut().ok_or("invalid message")?;
    if let Some(tool_name) = fields.remove("tool_name") {
        fields.entry("name").or_insert(tool_name);
    }
    if let Some(calls) = fields
        .get_mut("tool_calls")
        .filter(|calls| !calls.is_null())
    {
        let decoded: Vec<ExportToolCall> =
            serde_json::from_value(calls.take()).map_err(|_| "invalid tool calls")?;
        let decoded: Vec<ToolCall> = decoded.into_iter().map(ToolCall::from).collect();
        if decoded
            .iter()
            .any(|call| call.id.is_empty() || call.function.name.is_empty())
        {
            return Err("tool call missing ID or function name");
        }
        *calls = json!(decoded);
    }
    let message: Message = serde_json::from_value(row)
        .map_err(|_| "message cannot be represented as a Reformed transcript")?;
    match message.role {
        MessageRole::Tool if message.tool_call_id.as_deref().is_none_or(str::is_empty) => {
            return Err("tool result missing call ID");
        }
        MessageRole::Tool if message.content.is_none() => {
            return Err("tool result missing text content");
        }
        MessageRole::Assistant
            if message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty()) => {}
        MessageRole::Tool => {}
        _ if message.content.as_deref().is_none_or(str::is_empty) => {
            return Err("active message missing text or tool calls");
        }
        _ => {}
    }
    Ok(Some(message))
}

fn validate_tool_history(messages: &[Message]) -> Result<(), &'static str> {
    let mut used = HashSet::new();
    let mut pending = HashSet::new();
    for message in messages {
        let calls = message.tool_calls.as_deref().unwrap_or_default();
        if message.role != MessageRole::Assistant && !calls.is_empty() {
            return Err("tool calls must come from an assistant");
        }
        if message.role == MessageRole::Tool {
            let id = message
                .tool_call_id
                .as_deref()
                .ok_or("tool result missing call ID")?;
            if !pending.remove(id) {
                return Err("tool result without a matching pending call");
            }
            continue;
        }
        if !pending.is_empty() {
            return Err("tool call missing a result before the next turn");
        }
        for call in calls {
            if !used.insert(call.id.as_str()) {
                return Err("duplicate tool call ID");
            }
            pending.insert(call.id.as_str());
        }
    }
    if !pending.is_empty() {
        return Err("tool call missing a result at the end of the session");
    }
    Ok(())
}

/// Converts Hermes sessions one at a time and, given a target, writes each:
/// its snapshot under the sessions folder and its rows through the import.
pub(crate) struct SessionImporter<'a> {
    target: Option<(&'a Path, &'a SessionImport<'a>)>,
    ids: HashSet<String>,
    pub summary: HermesHistorySummary,
}

impl<'a> SessionImporter<'a> {
    pub(crate) fn new(target: Option<(&'a Path, &'a SessionImport<'a>)>) -> Self {
        Self {
            target,
            ids: HashSet::new(),
            summary: HermesHistorySummary::default(),
        }
    }

    /// Converts and, with a target, writes one session; `invalid` names the
    /// record in an error.
    pub(crate) fn add(
        &mut self,
        exported: ExportSession,
        invalid: &dyn Fn(&str) -> AgentError,
    ) -> Result<(), AgentError> {
        if !safe_session_id(&exported.id) || !self.ids.insert(exported.id.to_ascii_lowercase()) {
            return Err(invalid("invalid or duplicate session ID"));
        }
        let created_at =
            epoch_text(exported.started_at).ok_or_else(|| invalid("invalid start time"))?;
        let ended_at = exported
            .ended_at
            .map(|time| epoch_text(time).ok_or_else(|| invalid("invalid end time")))
            .transpose()?;
        if exported
            .last_activity_at
            .is_some_and(|time| epoch_time(time).is_none())
        {
            return Err(invalid("invalid activity time"));
        }
        // Like Hermes, last activity is the freshest of the rate-limited
        // `last_activity_at` heartbeat and every row's time, else the start.
        let mut activity = exported.last_activity_at;
        let mut messages = Vec::with_capacity(exported.messages.len());
        let mut recorded = Vec::with_capacity(exported.messages.len());
        for row in exported.messages {
            let time = row
                .get("timestamp")
                .filter(|time| !time.is_null())
                .map(|time| {
                    let seconds = time.as_f64();
                    seconds
                        .zip(seconds.and_then(epoch_text))
                        .ok_or_else(|| invalid("invalid message time"))
                })
                .transpose()?;
            if let Some((seconds, _)) = &time {
                activity = Some(activity.map_or(*seconds, |latest| latest.max(*seconds)));
            }
            match convert_message(row).map_err(invalid)? {
                Some(message) => {
                    messages.push(message);
                    recorded.push(time.map(|(_, text)| text));
                }
                None => self.summary.excluded_rows += 1,
            }
        }
        validate_tool_history(&messages).map_err(invalid)?;
        let activity = activity.unwrap_or(exported.started_at);
        let modified = epoch_time(activity).ok_or_else(|| invalid("invalid activity time"))?;
        let updated_at = epoch_text(activity).ok_or_else(|| invalid("invalid activity time"))?;
        self.summary.sessions += 1;
        self.summary.messages += messages.len();
        let Some((sessions, store)) = self.target else {
            return Ok(());
        };
        let snapshot = json!({
            "session_info": {
                "session_id": exported.id,
                "created_at": created_at,
                "model": exported.model,
                "title": exported.title,
                "source": exported.source,
                "parent_session_id": exported.parent_session_id,
                "message_count": messages.len()
            },
            "system_prompt": exported.system_prompt,
            "messages": messages,
        });
        let path = sessions.join(format!("{}.json", exported.id));
        let file = File::create_new(path).map_err(io_error)?;
        let mut writer = BufWriter::new(&file);
        serde_json::to_writer(&mut writer, &snapshot)
            .map_err(|e| AgentError::Io(format!("Could not write session snapshot: {e}")))?;
        writer.flush().map_err(io_error)?;
        file.set_times(FileTimes::new().set_modified(modified))
            .map_err(io_error)?;
        // A message without its own time takes the session's last activity.
        let messages: Vec<(Message, String)> = messages
            .into_iter()
            .zip(recorded)
            .map(|(message, time)| (message, time.unwrap_or_else(|| updated_at.clone())))
            .collect();
        // The session database is what `session_search` reads.
        store.add_session(&ImportedSession {
            id: &exported.id,
            model: exported.model.as_deref(),
            platform: exported.source.as_deref(),
            title: exported.title.as_deref(),
            system_prompt: exported.system_prompt.as_deref(),
            model_config: exported.model_config.as_deref(),
            parent_session_id: exported.parent_session_id.as_deref(),
            created_at: &created_at,
            updated_at: &updated_at,
            ended_at: ended_at.as_deref(),
            end_reason: exported.end_reason.as_deref(),
            messages: &messages,
        })
    }
}

fn import_records(
    input: File,
    sessions: &Path,
    store: &SessionImport<'_>,
) -> Result<HermesHistorySummary, AgentError> {
    import_records_with_limit(input, sessions, store, MAX_RECORD_BYTES)
}

fn import_records_with_limit(
    input: impl Read,
    sessions: &Path,
    store: &SessionImport<'_>,
    max_record_bytes: u64,
) -> Result<HermesHistorySummary, AgentError> {
    let mut importer = SessionImporter::new(Some((sessions, store)));
    let mut reader = BufReader::new(input);
    let mut bytes = Vec::new();
    let mut line = 0;
    loop {
        bytes.clear();
        let read = reader
            .by_ref()
            .take(max_record_bytes + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(io_error)?;
        if read == 0 {
            break;
        }
        line += 1;
        let invalid =
            |reason: &str| AgentError::Config(format!("Hermes export line {line}: {reason}"));
        if read as u64 > max_record_bytes {
            return Err(invalid("session exceeds the 64 MiB record limit"));
        }
        if bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let exported: ExportSession =
            serde_json::from_slice(&bytes).map_err(|_| invalid("invalid session record"))?;
        importer.add(exported, &invalid)?;
    }
    Ok(importer.summary)
}

fn io_error(error: io::Error) -> AgentError {
    AgentError::Io(format!("Hermes session import: {error}"))
}

#[cfg(windows)]
fn win32_result(success: i32) -> io::Result<()> {
    (success != 0)
        .then_some(())
        .ok_or_else(io::Error::last_os_error)
}

#[cfg(windows)]
fn require_persistent_acls(volume_flags: u32) -> io::Result<()> {
    use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;

    if volume_flags & FILE_PERSISTENT_ACLS == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "profile volume does not support persistent ACLs",
        ));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn create_private_profile(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, GetVolumeInformationByHandleW, FILE_FLAG_BACKUP_SEMANTICS,
    };

    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let directory = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(parent)?;
    let mut volume_flags = 0;
    // The directory handle and flags buffer remain valid for the call.
    let queried = unsafe {
        GetVolumeInformationByHandleW(
            directory.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut volume_flags,
            null_mut(),
            0,
        )
    };
    win32_result(queried)?;
    require_persistent_acls(volume_flags)?;

    let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    name.push(0);
    // Protected, inheritable full access for the owner, SYSTEM and administrators.
    let sddl: Vec<u16> = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0"
        .encode_utf16()
        .collect();
    let mut descriptor = null_mut();
    // The input is NUL-terminated and the output lives until LocalFree below.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    };
    win32_result(converted)?;
    let security = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // Both arguments remain valid for the synchronous directory creation.
    let created = unsafe { CreateDirectoryW(name.as_ptr(), &security) };
    let result = win32_result(created);
    // The descriptor was allocated by the Windows conversion function.
    unsafe { LocalFree(descriptor) };
    result
}

#[cfg(unix)]
pub(crate) fn create_private_profile(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path)
}

/// The absolute path a new profile directory will have: its existing parent,
/// resolved, joined to a name Windows can create.
pub(crate) fn new_profile_path(profile: &Path) -> io::Result<PathBuf> {
    let leaf = profile.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "A new profile directory name is required",
        )
    })?;
    #[cfg(windows)]
    {
        let name = leaf.to_string_lossy();
        if name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
            || name.chars().any(char::is_control)
            || name.ends_with([' ', '.'])
            || windows_device_name(&name)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid Windows profile directory name",
            ));
        }
    }
    let parent = profile
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(fs::canonicalize(parent)?.join(leaf))
}

/// Convert the export in a fresh profile, publishing the snapshots and session
/// database only after every record validates.
pub fn import_hermes_sessions(
    export: &Path,
    profile: &Path,
) -> Result<HermesHistorySummary, AgentError> {
    if !fs::metadata(export).map_err(io_error)?.is_file() {
        return Err(AgentError::Config(
            "Hermes export must be a regular file".into(),
        ));
    }
    let input = File::open(export).map_err(io_error)?;
    let profile = new_profile_path(profile).map_err(io_error)?;
    create_private_profile(&profile).map_err(io_error)?;
    let result = (|| {
        let stage = tempfile::tempdir_in(&profile).map_err(io_error)?;
        let sessions = stage.path().join("sessions");
        fs::create_dir(&sessions).map_err(io_error)?;
        let store = SessionPersistence::new(stage.path());
        let summary = store.import_sessions(|import| import_records(input, &sessions, import))?;
        fs::rename(store.db_path(), profile.join("sessions.db")).map_err(io_error)?;
        fs::rename(sessions, profile.join("sessions")).map_err(io_error)?;
        Ok(summary)
    })();
    if result.is_err() {
        // Only remove what this invocation created: a database already moved
        // in when the sessions rename failed, then the reserved directory.
        let _ = fs::remove_file(profile.join("sessions.db"));
        let _ = fs::remove_dir(&profile);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_device_ports_and_missing_profile_leaf_are_rejected() {
        assert!(!safe_session_id("com1"));
        assert!(!safe_session_id("lpt2"));
        assert!(safe_session_id("com10"));
        assert_eq!(
            new_profile_path(Path::new("/")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_profiles_reject_invalid_names_and_existing_destinations() {
        assert_eq!(
            require_persistent_acls(0).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        let root = tempfile::tempdir().unwrap();
        for name in ["bad*name", "control\nname", "trailing.", "com1"] {
            assert_eq!(
                new_profile_path(&root.path().join(name))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let profile = new_profile_path(&root.path().join("valid")).unwrap();
        create_private_profile(&profile).unwrap();
        assert!(profile.is_dir());
        assert_eq!(
            create_private_profile(&profile).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            create_private_profile(&root.path().join("bad\0name"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn import_records_rejects_oversized_line() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let store = SessionPersistence::new(dir.path());
        let err = store
            .import_sessions(|import| {
                import_records_with_limit(io::Cursor::new(b"123456789\n"), &sessions, import, 4)
            })
            .unwrap_err();
        assert!(err.to_string().contains("64 MiB record limit"), "{err}");
    }
}
