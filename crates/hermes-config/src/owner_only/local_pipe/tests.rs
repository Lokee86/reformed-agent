use std::ptr::{null, null_mut};
use std::time::Instant;

use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Security::{
    CreateWellKnownSid, DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary,
    WinLowLabelSid, SID_AND_ATTRIBUTES, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_QUERY,
};
use windows_sys::Win32::System::SystemServices::SE_GROUP_INTEGRITY;
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, OpenProcessToken,
    TerminateProcess, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
};

use super::*;

/// This process's token lowered to low integrity, as a sandbox would hold.
fn low_token() -> OwnedHandle {
    let (mut ours, mut low) = (null_mut(), null_mut());
    // A SID is at most 68 bytes.
    let mut sid = [0u32; 17];
    let mut size = size_of_val(&sid) as u32;
    // SAFETY: every pointer is to a live local of the size passed, and each
    // handle is owned once. The label's SID outlives the call reading it.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe {
        assert_ne!(
            OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE, &mut ours),
            0
        );
        let ours = OwnedHandle::from_raw_handle(ours);
        assert_ne!(
            DuplicateTokenEx(
                ours.as_raw_handle(),
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
                null(),
                SecurityImpersonation,
                TokenPrimary,
                &mut low,
            ),
            0
        );
        let low = OwnedHandle::from_raw_handle(low);
        assert_ne!(
            CreateWellKnownSid(
                WinLowLabelSid,
                null_mut(),
                sid.as_mut_ptr().cast(),
                &mut size
            ),
            0
        );
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: sid.as_mut_ptr().cast(),
                Attributes: SE_GROUP_INTEGRITY as u32,
            },
        };
        assert_ne!(
            SetTokenInformation(
                low.as_raw_handle(),
                TokenIntegrityLevel,
                (&raw const label).cast(),
                size_of_val(&label) as u32 + size,
            ),
            0
        );
        low
    }
}

/// A PowerShell process of this user, logon and session at low integrity.
struct LowChild(OwnedHandle);

impl LowChild {
    fn run(script: &str) -> Self {
        let mut command: Vec<u16> =
            format!("powershell.exe -NoProfile -NonInteractive -Command \"{script}\"\0")
                .encode_utf16()
                .collect();
        let token = low_token();
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut child = PROCESS_INFORMATION::default();
        // SAFETY: the command line is a live, mutable, NUL-terminated buffer
        // and the other pointers are to live locals. Each returned handle is
        // owned once.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe {
            assert_ne!(
                CreateProcessAsUserW(
                    token.as_raw_handle(),
                    null(),
                    command.as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    CREATE_NO_WINDOW,
                    null(),
                    null(),
                    &startup,
                    &mut child,
                ),
                0,
                "{}",
                io::Error::last_os_error()
            );
            drop(OwnedHandle::from_raw_handle(child.hThread));
            Self(OwnedHandle::from_raw_handle(child.hProcess))
        }
    }

    /// The exit code, once the script ends by itself.
    fn exit_code(&self) -> u32 {
        let mut code = 0;
        // SAFETY: the process handle is live and the code is a live local.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe {
            assert_eq!(
                WaitForSingleObject(self.0.as_raw_handle(), 20_000),
                WAIT_OBJECT_0
            );
            assert_ne!(GetExitCodeProcess(self.0.as_raw_handle(), &mut code), 0);
        }
        code
    }
}

impl Drop for LowChild {
    fn drop(&mut self) {
        // SAFETY: the process handle is live. Ending an ended process fails
        // harmlessly.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe { TerminateProcess(self.0.as_raw_handle(), 1) };
    }
}

/// The name .NET takes: without the 9 characters of the local pipe prefix.
fn short_name(home: &Path) -> String {
    let name = pipe_name(&canonical_home(home).unwrap()).unwrap();
    name[9..].to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_low_integrity_client_of_the_same_user_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut listener = bind(dir.path()).unwrap();
    // Low integrity may not write up, so the client attaches to read.
    let _client = LowChild::run(&format!(
        "$c = New-Object IO.Pipes.NamedPipeClientStream('.', '{}', 'In'); \
         $c.Connect(30000); $c.ReadByte()",
        short_name(dir.path())
    ));
    let server = tokio::time::timeout(Duration::from_secs(30), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let error = verify_client(&server).err().expect("low integrity client");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error:?}");
}

#[test]
fn a_low_integrity_listener_of_the_same_user_receives_no_request() {
    let dir = tempfile::tempdir().unwrap();
    let sid = current_user().unwrap();
    // The owner-only descriptor a real gateway uses: only identity differs.
    let listener = LowChild::run(&format!(
        "$s = New-Object IO.Pipes.PipeSecurity; \
         $s.SetSecurityDescriptorSddlForm('O:{sid}D:P(A;;FA;;;{sid})'); \
         $p = New-Object IO.Pipes.NamedPipeServerStream('{}', 'InOut', 1, 'Byte', 'None', 0, 0, $s); \
         $b = -1; try {{ $p.WaitForConnection(); $b = $p.ReadByte() }} catch {{}}; exit ($b + 1)",
        short_name(dir.path())
    ));
    let deadline = Instant::now() + Duration::from_secs(30);
    let error = loop {
        let error = exchange(dir.path(), b"identify\n", Duration::from_secs(3))
            .err()
            .expect("low integrity listener");
        if error.kind() != io::ErrorKind::NotFound {
            break error;
        }
        assert!(Instant::now() < deadline, "the listener never started");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error:?}");
    // The client left, or it read end of file: never the first byte of a request.
    assert_eq!(listener.exit_code(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listener_without_the_owner_only_descriptor_receives_no_request() {
    let dir = tempfile::tempdir().unwrap();
    let name = pipe_name(&canonical_home(dir.path()).unwrap()).unwrap();
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(name)
        .unwrap();
    let home = dir.path().to_owned();
    let request =
        tokio::task::spawn_blocking(move || exchange(&home, b"identify\n", Duration::from_secs(3)));
    // The client may leave before or after this end accepts it.
    let connected = server.connect().await.is_ok();
    let mut first = [0; 1];
    assert!(!connected || !matches!(server.read(&mut first).await, Ok(1)));
    let error = request.await.unwrap().err().expect("unverified listener");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error:?}");
}

#[test]
fn invalid_request_frames_and_non_directories_never_open_a_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ordinary-file");
    std::fs::write(&file, b"untouched").unwrap();
    for data in [
        vec![],
        b"missing terminator".to_vec(),
        b"one\ntwo\n".to_vec(),
        vec![b'\n'; MAX_LINE + 1],
    ] {
        let err = exchange(&file, &data, Duration::from_secs(2))
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
    let err = exchange(&file, b"identify\n", Duration::from_secs(2))
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::NotADirectory);
    assert_eq!(std::fs::read(file).unwrap(), b"untouched");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_include_the_terminator_in_the_limit_and_reject_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let mut listener = bind(dir.path()).unwrap();
    for size in [MAX_LINE, MAX_LINE + 1] {
        let home = dir.path().to_owned();
        let task = tokio::task::spawn_blocking(move || {
            let mut request = vec![b'a'; MAX_LINE];
            request[MAX_LINE - 1] = b'\n';
            exchange(&home, &request, Duration::from_secs(5))
        });
        let mut stream = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut request = vec![0; MAX_LINE];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(request.last(), Some(&b'\n'));
        let mut bytes = vec![b'b'; size];
        bytes[size - 1] = b'\n';
        stream.write_all(&bytes).await.unwrap();
        let result = task.await.unwrap();
        if size == MAX_LINE {
            assert_eq!(result.unwrap().line, bytes);
        } else {
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidData);
        }
    }
}

#[tokio::test]
async fn busy_listener_stops_retrying_at_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let _listener = bind(dir.path()).unwrap();
    let name = pipe_name(&canonical_home(dir.path()).unwrap()).unwrap();
    let _occupied = ClientOptions::new().open(name).unwrap();
    let err = exchange(dir.path(), b"identify\n", Duration::from_millis(80))
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}

#[tokio::test]
async fn a_client_that_left_unserved_does_not_stop_the_next_accept() {
    let dir = tempfile::tempdir().unwrap();
    let mut listener = bind(dir.path()).unwrap();
    let name = pipe_name(&canonical_home(dir.path()).unwrap()).unwrap();
    drop(ClientOptions::new().open(&name).unwrap());
    let wait = Duration::from_secs(5);
    let mut gone = tokio::time::timeout(wait, listener.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(!matches!(gone.read(&mut [0; 1]).await, Ok(1)));
    let _client = ClientOptions::new().open(&name).unwrap();
    tokio::time::timeout(wait, listener.accept())
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn an_ordinary_file_proves_neither_a_peer_nor_an_identity() {
    let file = tempfile::tempfile().unwrap();
    let err = peer(&file, true).err().expect("not a named pipe");
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    let handle = OwnedHandle::from(file);
    assert!(identity(&handle).is_err());
}

#[test]
fn a_low_integrity_token_of_this_user_differs_only_in_integrity() {
    let ours = identity(&process_token(None).unwrap()).unwrap();
    // Medium (0x2000) or above: tests never run at low integrity.
    assert!(ours.integrity >= 0x2000, "{ours:?}");
    let low = identity(&low_token()).unwrap();
    assert_eq!(
        low,
        Identity {
            integrity: 0x1000,
            ..ours
        }
    );
}

#[test]
fn discovery_requires_private_atomic_records_before_attaching() {
    use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
    for flags in [0, FILE_PERSISTENT_ACLS, FILE_SUPPORTS_HARD_LINKS] {
        assert_eq!(
            check_profile_volume(flags).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
    check_profile_volume(FILE_PERSISTENT_ACLS | FILE_SUPPORTS_HARD_LINKS).unwrap();
}

#[test]
fn local_names_are_profile_specific_and_match_the_upstream_normalisation() {
    let plain = pipe_name(Path::new(r"C:\Users\Example\Agent")).unwrap();
    assert_eq!(
        plain,
        pipe_name(Path::new(r"\\?\C:\USERS\EXAMPLE\Agent")).unwrap()
    );
    assert_ne!(
        plain,
        pipe_name(Path::new(r"C:\Users\Other\Agent")).unwrap()
    );
    assert!(check_drive(Path::new(r"\\host\share\Agent")).is_err());
    assert!(check_drive(Path::new(r"\\?\UNC\host\share\Agent")).is_err());
    assert!(check_drive(Path::new("relative")).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_ends_check_identity_and_the_listener_keeps_its_claim() {
    let dir = tempfile::tempdir().unwrap();
    let mut listener = bind(dir.path()).unwrap();
    assert!(bind(dir.path()).is_err());
    for _ in 0..12 {
        let home = dir.path().to_path_buf();
        let request = tokio::task::spawn_blocking(move || {
            exchange(&home, b"identify\n", Duration::from_secs(3))
        });
        let mut server = tokio::time::timeout(Duration::from_secs(4), listener.accept())
            .await
            .unwrap()
            .unwrap();

        let mut buf = [0; 9];
        assert!(bind(dir.path()).is_err());
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, *b"identify\n");
        assert!(verify_client(&server).unwrap().is_alive());
        server.write_all(b"ready\n").await.unwrap();
        let reply = request.await.unwrap().unwrap();
        assert_eq!(reply.line, b"ready\n");
        assert_eq!(reply.server.pid, std::process::id());
        server.disconnect().unwrap();
    }
}
