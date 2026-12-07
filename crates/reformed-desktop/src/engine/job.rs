//! A kill-on-close job object around the engine on Windows: when the app's last handle to it
//! closes, however the app ends, the operating system ends the engine and anything it started.
//! Elsewhere there is nothing to hold: the engine's standard input pipe does that work.

#[cfg(windows)]
pub use windows::Job;

#[cfg(not(windows))]
pub use other::Job;

#[cfg(not(windows))]
mod other {
    use std::io;
    use std::process::Child;

    /// Nothing to hold on this system.
    pub struct Job;

    impl Job {
        pub fn attach(_child: &Child) -> io::Result<Job> {
            Ok(Job)
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    /// The job; dropping it (or the app ending) ends every process in it. Its handle is not
    /// inheritable, so no child holds it open.
    pub struct Job(HANDLE);

    /// The system's last error, when `ok` is false.
    fn check(ok: bool) -> io::Result<()> {
        ok.then_some(()).ok_or_else(io::Error::last_os_error)
    }

    impl Job {
        /// Puts `child` in a new kill-on-close job. When `child` was spawned with
        /// `CREATE_SUSPENDED`, no instruction has run yet so no descendant can escape the job.
        pub fn attach(child: &Child) -> io::Result<Job> {
            // SAFETY: no arguments to validate: no attributes and no name.
            // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            check(!handle.is_null())?;
            let job = Job(handle);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = std::mem::size_of_val(&limits) as u32;
            let limits = std::ptr::addr_of!(limits).cast::<c_void>();
            // SAFETY: the handle is a live job, the pointer and size describe `limits`, and
            // `child` owns its live process handle for the call.
            // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
            let done = unsafe {
                SetInformationJobObject(handle, JobObjectExtendedLimitInformation, limits, size)
                    != 0
                    && AssignProcessToJobObject(handle, child.as_raw_handle()) != 0
            };
            check(done)?;
            Ok(job)
        }

        /// Resumes every thread of `child` after it was spawned with `CREATE_SUSPENDED` and
        /// attached to a [`Job`].
        pub fn resume(child: &Child) -> io::Result<()> {
            let pid = child.id();
            // SAFETY: TH32CS_SNAPTHREAD enumerates threads with no pointer arguments.
            // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
            let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
            check(snap != INVALID_HANDLE_VALUE)?;
            struct Snap(HANDLE);
            impl Drop for Snap {
                fn drop(&mut self) {
                    // SAFETY: `snap` is a valid snapshot handle created above and closed once.
                    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
                    unsafe { CloseHandle(self.0) };
                }
            }
            let _snap = Snap(snap);
            let mut entry = THREADENTRY32 {
                dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
                ..Default::default()
            };
            // SAFETY: `snap` is live and `entry.dwSize` is initialised to `size_of::<THREADENTRY32>()`.
            // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
            let mut has = unsafe { Thread32First(snap, &mut entry) != 0 };
            let mut resumed = false;
            while has {
                if entry.th32OwnerProcessID == pid {
                    let tid = entry.th32ThreadID;
                    // SAFETY: `tid` is an OS thread ID owned by `pid`.
                    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
                    let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, tid) };
                    check(!thread.is_null())?;
                    // SAFETY: `thread` is a live handle with `THREAD_SUSPEND_RESUME` rights; closed once below.
                    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
                    let prev = unsafe {
                        let prev = ResumeThread(thread);
                        CloseHandle(thread);
                        prev
                    };
                    check(prev != u32::MAX)?;
                    resumed = true;
                }
                // SAFETY: `snap` is live and `entry.dwSize` remains valid.
                // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
                has = unsafe { Thread32Next(snap, &mut entry) != 0 };
            }
            check(resumed)
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle was created here and is closed once, here.
            // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
            unsafe { CloseHandle(self.0) };
        }
    }
}
