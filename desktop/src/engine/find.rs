//! Locating the sibling `reformed` engine executable beside the running desktop binary.

use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

/// Fixed package locations checked after the folder beside the app on Linux.
#[cfg(target_os = "linux")]
pub(super) const FALLBACKS: &[&str] = &["/usr/bin/reformed"];
#[cfg(not(target_os = "linux"))]
pub(super) const FALLBACKS: &[&str] = &[];

/// Resolves the app's executable path by following symlinks so lookups run beside the real binary.
pub fn resolve(exe: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(exe).map_err(|err| {
        format!(
            "The app cannot find where it is installed ({}): {err}",
            exe.display()
        )
    })
}

/// Finds `reformed[.exe]`, then `hermes[.exe]`, beside an absolute `exe` path, then checks
/// `fallbacks`. Never reads `REFORMED_AGENT_BIN` or searches `PATH`.
pub fn locate(exe: &Path, fallbacks: &[PathBuf]) -> Result<PathBuf, String> {
    if !exe.is_absolute() {
        return Err(format!(
            "The app's own path ({}) is not an absolute path, so the engine cannot be looked for beside it.",
            exe.display()
        ));
    }
    let suffix = env::consts::EXE_SUFFIX;
    let installed = format!("reformed{suffix}");
    let alias = format!("hermes{suffix}");
    let dir = exe.parent().unwrap_or(exe);
    let candidates = [dir.join(&installed), dir.join(&alias)];
    candidates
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
