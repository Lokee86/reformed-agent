//! Joining a relative path below a folder without leaving it.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// `base/rel` when `rel` is a path of plain names that stays below `base`; `None` otherwise.
///
/// Refused: an empty `rel`; a root, drive, `.` or `..` component; a name that is not one plain
/// file name on this platform (see [`plain_name`]); a symlink or junction at any step below
/// `base`, so links are never followed; and, as a last check, a result whose existing part does
/// not resolve inside the resolved `base`. On Windows `PathBuf::push` replaces the whole path for
/// a component such as `C:name`, which is why each name is checked before it is pushed.
pub fn join_confined(base: &Path, rel: &str) -> Option<PathBuf> {
    let root = fs::canonicalize(base).ok()?;
    let mut path = base.to_path_buf();
    for part in Path::new(rel).components() {
        match part {
            Component::Normal(name) if plain_name(name.to_str()?, cfg!(windows)) => path.push(name),
            _ => return None,
        }
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
    }
    let resolved = path.ancestors().find_map(|p| fs::canonicalize(p).ok())?;
    (path != base && resolved.starts_with(root)).then_some(path)
}

/// Whether `name` is one plain file name. On Unix every component name is. On Windows a name is
/// refused when it holds `:` (a drive such as `C:` or a stream such as `a:b`), a character
/// Windows forbids or a control character, ends in `.` or a space (which Windows trims), or is a
/// reserved device name with or without an extension (`NUL`, `nul.txt`, `COM1`).
fn plain_name(name: &str, windows: bool) -> bool {
    if !windows {
        return true;
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let stem = stem.to_ascii_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix)
            .is_some_and(|n| n.chars().count() == 1 && "0123456789\u{b9}\u{b2}\u{b3}".contains(n))
    };
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str())
        || numbered("COM")
        || numbered("LPT");
    !device
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_names_stay_below_the_base() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        assert_eq!(
            join_confined(base, "cron/job.json"),
            Some(base.join("cron").join("job.json"))
        );
        for rel in [
            "",
            ".",
            "./x",
            "..",
            "../x",
            "a/../../x",
            "/abs",
            "a//../..",
        ] {
            assert_eq!(join_confined(base, rel), None, "{rel}");
        }
    }

    #[test]
    fn windows_names_that_are_not_plain_files_are_refused() {
        for name in ["a.json", "nul-ish", "COM", "COM10", "LPTx", "cons.d", "a b"] {
            assert!(plain_name(name, true), "{name}");
        }
        for name in [
            "C:",
            "C:name",
            "a:b",
            "x?",
            "x*",
            "x\"",
            "<x>",
            "x|y",
            "x\u{7}",
            "name.",
            "name ",
            "NUL",
            "nul.txt",
            "Con",
            "aux .x",
            "COM1",
            "lpt9",
            "COM\u{b9}",
            "CONIN$",
        ] {
            assert!(!plain_name(name, true), "{name}");
        }
        assert!(plain_name("C:name", false));
    }

    #[test]
    fn a_base_that_does_not_resolve_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(join_confined(&tmp.path().join("missing"), "x"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_below_the_base_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (base, outside) = (tmp.path().join("base"), tmp.path().join("outside"));
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("link")).unwrap();
        assert_eq!(join_confined(&base, "link"), None);
        assert_eq!(join_confined(&base, "link/x"), None);
    }

    /// A drive or device name in any component would replace or leave the path on Windows.
    #[cfg(windows)]
    #[test]
    fn drive_stream_device_and_trimmed_names_are_refused_on_windows() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        for rel in [
            "C:",
            "C:name",
            "pairing/C:x.json",
            "state-snapshots/C:",
            r"\\?\C:\x",
            r"\\server\share\x",
            "//server/share/x",
            "NUL",
            "a/nul.txt",
            "COM1",
            "name.",
            "name ",
            "a:stream",
        ] {
            assert_eq!(join_confined(base, rel), None, "{rel}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_below_the_base_is_refused_on_windows() {
        let tmp = tempfile::tempdir().unwrap();
        let (base, outside) = (tmp.path().join("base"), tmp.path().join("outside"));
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(base.join("link"))
            .arg(&outside)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        assert_eq!(join_confined(&base, "link"), None);
        assert_eq!(join_confined(&base, "link/x"), None);
    }
}
