//! Platform-specific child process command construction.

use std::path::Path;
use std::process::Command;

/// Constructs a child engine `Command`, suppressing console window flash on Windows.
pub(super) fn new_child_command(program: &Path) -> Command {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new(program);
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    {
        Command::new(program)
    }
}
