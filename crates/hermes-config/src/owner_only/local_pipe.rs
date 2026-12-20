//! Local Windows control channel for a single desktop profile.
//! Only the same user in the same logon, elevation and integrity context can attach.
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, HANDLE, WAIT_TIMEOUT};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenElevation,
    TokenIntegrityLevel, TokenSessionId, TokenStatistics, TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL,
    TOKEN_STATISTICS,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileCaseSensitiveInfo, GetDriveTypeW, GetFileInformationByHandleEx, FILE_CASE_SENSITIVE_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, SECURITY_IDENTIFICATION,
};
use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};
use windows_sys::Win32::System::SystemServices::{
    FILE_CS_FLAG_CASE_SENSITIVE_DIR, FILE_SUPPORTS_HARD_LINKS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};
use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE};

use super::windows::{current_user, process_token, user_from_token, Current, Descriptor};

fn refused() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "cannot verify local gateway owner",
    )
}

fn require_verified(verified: bool) -> io::Result<()> {
    if verified {
        Ok(())
    } else {
        Err(refused())
    }
}

fn check_drive(path: &Path) -> io::Result<()> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(refused());
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return Err(refused());
    };
    let drive = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: drive is a NUL-terminated absolute drive root.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let kind = unsafe { GetDriveTypeW(drive.as_ptr()) };
    require_verified(matches!(
        kind,
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK
    ))
}

/// Resolve aliases once and reject shares and mapped network drives.
pub fn canonical_home(home: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(home)?;
    check_drive(&absolute)?;
    let home = std::fs::canonicalize(absolute)?;
    check_drive(&home)?;
    if !home.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    // The desktop must publish its private recovery record before sending.
    // Check the resolved directory, which can be on a mounted volume.
    check_profile_volume(super::windows::volume_flags(&open_directory(&home)?)?)?;
    Ok(home)
}

fn check_profile_volume(flags: u32) -> io::Result<()> {
    super::windows::keeps_acls(flags)?;
    if flags & FILE_SUPPORTS_HARD_LINKS == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the shared gateway profile needs a local volume with file permissions and hard links, such as NTFS",
        ));
    }
    Ok(())
}

fn open_directory(dir: &Path) -> io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
}

fn case_sensitive(dir: &Path) -> bool {
    let Ok(file) = open_directory(dir) else {
        return false;
    };
    let mut info = FILE_CASE_SENSITIVE_INFO::default();
    // SAFETY: file is live. The buffer and its size match FileCaseSensitiveInfo.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileCaseSensitiveInfo,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
        )
    };
    ok != 0 && info.Flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR != 0
}

// Match gateway/control_socket.py's windows_pipe_name on normal Windows drives.
// Keep the canonical spelling when the filesystem distinguishes case.
fn pipe_name(home: &Path) -> io::Result<String> {
    let path = home.to_str().ok_or_else(refused)?;
    let mut normalized = path
        .strip_prefix("\\\\?\\")
        .unwrap_or(path)
        .replace('/', "\\");
    if !home.ancestors().skip(1).any(case_sensitive) {
        normalized = normalized.to_lowercase();
    }
    let hash = hermes_core::audit_ledger::sha256_hex(normalized.as_bytes());
    Ok(format!(r"\\.\pipe\hermes-gateway-{}", &hash[..16]))
}

fn descriptor() -> io::Result<Descriptor> {
    let sid = current_user()?;
    Descriptor::parse(&format!("O:{sid}D:P(A;;FA;;;{sid})"))
}

/// Keep the name claimed continuously. A fresh handle for each connection
/// prevents a previous client's buffered bytes or EOF reaching its successor.
pub struct Listener {
    name: String,
    next: NamedPipeServer,
}

impl Listener {
    /// A client that left before this call still yields its stream, which
    /// reads as closed.
    pub async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        self.next.connect().await?;
        let next = create(&self.name, false)?;
        Ok(std::mem::replace(&mut self.next, next))
    }
}

/// Only the initial listener may claim a new profile.
pub fn bind(home: &Path) -> io::Result<Listener> {
    let name = pipe_name(&canonical_home(home)?)?;
    let next = create(&name, true)?;
    Ok(Listener { name, next })
}

fn create(name: &str, first: bool) -> io::Result<NamedPipeServer> {
    let security = descriptor()?;
    let mut attributes = security.attributes();
    // SAFETY: the descriptor and SECURITY_ATTRIBUTES live through CreateNamedPipeW.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, (&raw mut attributes).cast())
    }
}

#[derive(Debug, PartialEq)]
struct Identity {
    sid: String,
    logon: (i32, u32),
    session: u32,
    elevated: bool,
    /// The mandatory label's RID, so a lower-integrity process of the same
    /// user, such as a sandboxed one, cannot pose as either peer.
    integrity: u32,
}

fn identity(token: &OwnedHandle) -> io::Result<Identity> {
    let mut stats = TOKEN_STATISTICS::default();
    let mut session = 0u32;
    let mut elevation = TOKEN_ELEVATION::default();
    for (class, data, size) in [
        (
            TokenStatistics,
            (&raw mut stats).cast(),
            size_of_val(&stats),
        ),
        (
            TokenSessionId,
            (&raw mut session).cast(),
            size_of_val(&session),
        ),
        (
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of_val(&elevation),
        ),
    ] {
        let mut written = 0;
        // SAFETY: each class is paired with a live, aligned buffer of its exact
        // Win32 type and size. The token is open for TOKEN_QUERY throughout.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                class,
                data,
                size as u32,
                &mut written,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        require_verified(written as usize == size)?;
    }
    // TOKEN_MANDATORY_LABEL (16 bytes) and its SID (at most 68 bytes), 8-byte
    // aligned for the pointer it holds.
    let mut label = [0u64; 16];
    let mut written = 0;
    // SAFETY: label is a live, aligned buffer of the size passed. The token is
    // open for TOKEN_QUERY throughout.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let read = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenIntegrityLevel,
            label.as_mut_ptr().cast(),
            size_of_val(&label) as u32,
            &mut written,
        )
    } != 0;
    let header = size_of::<TOKEN_MANDATORY_LABEL>() as u32;
    require_verified(read && written >= header)?;
    // SAFETY: on success label starts with a TOKEN_MANDATORY_LABEL whose SID
    // lies in label. The RID is the SID's last sub-authority.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let integrity = unsafe {
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let last = u32::from(*GetSidSubAuthorityCount(sid)).checked_sub(1);
        *GetSidSubAuthority(sid, last.ok_or_else(refused)?)
    };
    Ok(Identity {
        sid: user_from_token(token, &mut [0u64; 16])?,
        logon: (
            stats.AuthenticationId.HighPart,
            stats.AuthenticationId.LowPart,
        ),
        session,
        elevated: elevation.TokenIsElevated != 0,
        integrity,
    })
}

/// Keep the verified peer's process and token alive until this exchange ends.
pub struct Peer {
    pub pid: u32,
    process: OwnedHandle,
    _token: OwnedHandle,
}

impl Peer {
    /// A process whose handle has been signalled has already exited.
    pub fn is_alive(&self) -> bool {
        // SAFETY: process is live as a handle with SYNCHRONIZE access.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }
}

fn peer(pipe: &impl AsRawHandle, server: bool) -> io::Result<Peer> {
    let mut pid = 0;
    let get_pid = if server {
        GetNamedPipeServerProcessId
    } else {
        GetNamedPipeClientProcessId
    };
    // SAFETY: the connected pipe and the output buffer are live throughout.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let found = unsafe { get_pid(pipe.as_raw_handle(), &mut pid) };
    require_verified(found != 0 && pid != 0)?;
    // SAFETY: OpenProcess validates the PID and returns an owned handle or null.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let raw: HANDLE = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    require_verified(!raw.is_null())?;
    // SAFETY: the non-null result above has a single owner.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let token = process_token(Some(process.as_raw_handle()))?;
    let current = process_token(None)?;
    require_verified(identity(&token)? == identity(&current)?)?;
    let peer = Peer {
        pid,
        process,
        _token: token,
    };
    require_verified(peer.is_alive())?;
    Ok(peer)
}

/// Check the client before dispatching even a discovery request.
pub fn verify_client(pipe: &NamedPipeServer) -> io::Result<Peer> {
    peer(pipe, false)
}

/// A bounded reply and the verified server that sent it.
pub struct Reply {
    pub line: Vec<u8>,
    pub server: Peer,
}

/// Maximum size of a control request or reply, including the newline.
pub const MAX_LINE: usize = 64 << 10;

async fn exchange_inner(name: &str, request: &[u8]) -> io::Result<Reply> {
    let mut pipe = loop {
        match ClientOptions::new()
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(name)
        {
            Ok(pipe) => break pipe,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(e) => return Err(e),
        }
    };
    let server = peer(&pipe, true)?;
    let current = Current::read(&pipe).map_err(|_| refused())?;
    let expected = descriptor()?;
    require_verified(current.matches(&expected)? && server.is_alive())?;
    pipe.write_all(request).await?;
    let mut reply = Vec::new();
    let mut reader = BufReader::new(pipe.take(MAX_LINE as u64 + 1));
    reader.read_until(b'\n', &mut reply).await?;
    if reply.len() > MAX_LINE || !reply.ends_with(b"\n") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Reply {
        line: reply,
        server,
    })
}

/// One newline-framed request. Both the CLI and the desktop call this from
/// synchronous code, sometimes on a thread already hosting a Tokio runtime.
pub fn exchange(home: &Path, request: &[u8], timeout: Duration) -> io::Result<Reply> {
    if request.len() > MAX_LINE
        || request
            .strip_suffix(b"\n")
            .is_none_or(|line| line.contains(&b'\n'))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name = pipe_name(&canonical_home(home)?)?;
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                rt.block_on(async {
                    tokio::time::timeout(timeout, exchange_inner(&name, request))
                        .await
                        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
                })
            })?
            .join()
            .map_err(|_| io::Error::other("the gateway control thread stopped"))?
    })
}

#[cfg(test)]
mod tests;
