//! Explicit environment allow-list for the private child gateway process.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;

/// Exact variable names forwarded to the child process, matched ASCII case-insensitively.
///
/// Provider keys, `REFORMED_AGENT_BIN`, `REFORMED_AGENT_HOME`, `HERMES_AGENT_ULTRA_HOME`, and
/// `HERMES_DASHBOARD_SESSION_TOKEN` are intentionally excluded. `HERMES_DATA_DIR_SUFFIX`,
/// `HERMES_MANAGED_DIR`, and `HERMES_IGNORE_USER_CONFIG` are explicitly allow-listed as
/// non-secret profile/policy selectors without adding any `HERMES_` prefix rule.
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
    "HERMES_DATA_DIR_SUFFIX",
    "HERMES_MANAGED_DIR",
    "HERMES_IGNORE_USER_CONFIG",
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

/// Returns whether `name` is permitted through the child environment scrub.
#[must_use]
pub fn is_allowed_env_name(name: &OsStr) -> bool {
    let upper = name.to_string_lossy().to_ascii_uppercase();
    PASSED.contains(&upper.as_str()) || PASSED_PREFIXES.iter().any(|p| upper.starts_with(p))
}

/// Filters `vars` through the explicit allow-list and pins `HERMES_HOME` to `home`.
#[must_use]
pub fn child_env(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    home: &Path,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = vars
        .into_iter()
        .filter(|(name, _)| is_allowed_env_name(name))
        .collect();
    env.push((OsString::from("HERMES_HOME"), home.as_os_str().to_owned()));
    env
}
