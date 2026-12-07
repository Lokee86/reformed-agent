//! Finding the engine, and choosing what the child may know.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Absolute paths tried after the folder beside the app: where the Linux packages put the
/// engine (a fixed location, not a search).
#[cfg(target_os = "linux")]
pub(super) const FALLBACKS: &[&str] = &["/usr/bin/reformed"];
#[cfg(not(target_os = "linux"))]
pub(super) const FALLBACKS: &[&str] = &[];

/// The app's own executable with its symlinks followed, so a launch through a link looks beside
/// the real program and not beside the link. (Windows gives the real path already.)
#[cfg(windows)]
pub fn resolve(exe: &Path) -> Result<PathBuf, String> {
    Ok(exe.to_owned())
}

/// The app's own executable with its symlinks followed, so a launch through a link looks beside
/// the real program and not beside the link.
#[cfg(not(windows))]
pub fn resolve(exe: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(exe).map_err(|err| {
        format!(
            "The app cannot find where it is installed ({}): {err}",
            exe.display()
        )
    })
}

/// Look beside the app for the installed engine, then its `hermes` alias, then try the named
/// package fallbacks. An absolute app path keeps lookup independent of the working folder.
pub fn locate(exe: &Path, fallbacks: &[PathBuf]) -> Result<PathBuf, String> {
    if !exe.is_absolute() {
        return Err(format!(
            "The app's own path ({}) is not an absolute path, so the engine cannot be looked for beside it.",
            exe.display()
        ));
    }
    let suffix = std::env::consts::EXE_SUFFIX;
    let installed = format!("reformed{suffix}");
    let alias = format!("hermes{suffix}");
    let dir = exe.parent().unwrap_or(exe);
    [dir.join(&installed), dir.join(&alias)]
        .into_iter()
        .chain(fallbacks.iter().cloned())
        .find(|path| path.is_file())
        .ok_or_else(|| {
            format!(
                "The Reformed Agent engine ({installed} or {alias}) was not found next to this app, in {}. Reinstall Reformed Agent.",
                dir.display()
            )
        })
}

/// Names the child needs to run and to reach the network and the desktop, compared without
/// regard to case (Windows names have none). Provider keys are not here: the engine reads its
/// own saved keys from the home. `REFORMED_AGENT_BIN` and `HERMES_DASHBOARD_SESSION_TOKEN` are
/// left out on purpose, the first because it redirects the `hermes` launcher.
const PASSED: &[&str] = &[
    "PATH",
    "PATHEXT",
    "HOME",
    "USER",
    "USERNAME",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "USERPROFILE",
    "USERDOMAIN",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];
const PASSED_PREFIXES: &[&str] = &["LC_", "XDG_"];

/// The child's whole environment: the named variables of `vars`, and `HERMES_HOME` set to the
/// home the app serves so both agree on it whatever the app's own environment said.
pub fn child_env(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    home: &Path,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<_> = vars
        .into_iter()
        .filter(|(name, _)| {
            let name = name.to_string_lossy().to_ascii_uppercase();
            PASSED.contains(&name.as_str()) || PASSED_PREFIXES.iter().any(|p| name.starts_with(p))
        })
        .collect();
    env.push(("HERMES_HOME".into(), home.as_os_str().to_owned()));
    env
}
