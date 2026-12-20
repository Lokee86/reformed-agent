//! Safe host-path parsing and handle-relative, no-follow traversal for `image.attach`.

use std::path::{Component, Path, PathBuf};

use super::{Refused, SensitivePolicy};

/// A resolved local image: `path` keeps the client-named path (`cwd.join(...)`) for display name
/// and extension checks, whilst `file` is the already-opened regular file handle returned by
/// handle-relative traversal so the path is never re-opened.
pub(super) struct Found {
    pub(super) path: PathBuf,
    pub(super) file: std::fs::File,
}

/// Maximum symlink hops resolved whilst walking a path (POSIX `SYMLOOP_MAX`).
const MAX_SYMLINK_DEPTH: usize = 40;

/// The image file `raw` names and the words after it, as upstream's `image.attach` reads a
/// terminal drop: a dropped path when `raw` starts like one, else its first token. `None` when
/// it names no file.
pub(super) fn image_path(
    raw: &str,
    cwd: &Path,
    hermes_home: Option<&Path>,
) -> Result<Option<(Found, String)>, Refused> {
    let policy = SensitivePolicy::from_env(hermes_home)?;
    if let Some(found) = dropped_with(raw, cwd, &policy)? {
        return Ok(Some(found));
    }
    let (token, remainder) = split_path_input(raw);
    Ok(resolve_with(&token, cwd, &policy)?.map(|found| (found, remainder)))
}

fn starts_like_path(text: &str, quoted: bool) -> bool {
    let unquoted = if quoted { &text[1..] } else { text };
    let bytes = unquoted.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    ["/", "~", "./", "../"]
        .iter()
        .any(|p| unquoted.starts_with(p))
        || (!quoted && is_file_url(unquoted))
        || drive
}

/// Upstream's `_detect_file_drop`: a path at the start of `raw` (optionally quoted; `/`, `~`,
/// `./`, `../`, a drive prefix, or unquoted `file://`), with the words after it.
#[cfg(test)]
pub(super) fn dropped(raw: &str, cwd: &Path) -> Result<Option<(Found, String)>, Refused> {
    let policy = SensitivePolicy::from_env(None)?;
    dropped_with(raw, cwd, &policy)
}

pub(super) fn dropped_with(
    raw: &str,
    cwd: &Path,
    policy: &SensitivePolicy,
) -> Result<Option<(Found, String)>, Refused> {
    let text = raw.trim();
    let quoted = text.starts_with(['"', '\'']);
    if !starts_like_path(text, quoted) {
        return Ok(None);
    }
    let (token, remainder) = split_path_input(text);
    if quoted {
        return Ok(resolve_with(&token, cwd, policy)?.map(|found| (found, remainder)));
    }
    let mut refused = None;
    let candidates = std::iter::once((text, ""))
        .chain((token != text).then_some((token.as_str(), remainder.as_str())))
        .chain(
            text.match_indices(' ')
                .rev()
                .map(|(pos, _)| (text[..pos].trim_end(), text[pos + 1..].trim())),
        );
    for (candidate, rest) in candidates {
        match resolve_with(candidate, cwd, policy) {
            Ok(Some(found)) => return Ok(Some((found, rest.to_string()))),
            Ok(None) => {}
            Err(err) => {
                refused.get_or_insert(err);
            }
        }
    }
    refused.map_or(Ok(None), Err)
}

fn split_quoted_path(raw: &str, quote: u8) -> (String, String) {
    let mut iter = raw.bytes().enumerate().skip(1);
    while let Some((pos, byte)) = iter.next() {
        if byte == b'\\' {
            let _ = iter.next();
        } else if byte == quote {
            let (head, tail) = raw.split_at(pos);
            return (head[1..].to_string(), tail[1..].trim().to_string());
        }
    }
    (raw[1..].to_string(), String::new())
}

/// Upstream's `_split_path_input`: a leading path token, quoted or with `\ ` escapes, and the
/// text after it.
pub(super) fn split_path_input(raw: &str) -> (String, String) {
    let raw = raw.trim();
    let bytes = raw.as_bytes();
    if let Some(&quote @ (b'"' | b'\'')) = bytes.first() {
        return split_quoted_path(raw, quote);
    }
    let mut pos = 0;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' if bytes.get(pos + 1) == Some(&b' ') => pos += 2,
            b' ' => break,
            _ => pos += 1,
        }
    }
    (
        raw[..pos].replace("\\ ", " "),
        raw[pos..].trim().to_string(),
    )
}

/// Whether `text` begins with the `file://` URI scheme (case-insensitive).
fn is_file_url(text: &str) -> bool {
    text.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
}

fn is_drive_relative(bytes: &[u8]) -> bool {
    let [b'a'..=b'z' | b'A'..=b'Z', b':', rest @ ..] = bytes else {
        return false;
    };
    !matches!(rest.first(), Some(b'/' | b'\\'))
}

fn has_double_leading_separator(shown: &str) -> bool {
    let mut lead = shown.chars();
    matches!(lead.next(), Some('/' | '\\')) && matches!(lead.next(), Some('/' | '\\'))
}

/// Refuses 2 leading separators in any mix (`\\host\share`, `\\?\`, `\\.\`, `//host`, `/\host`,
/// `\/host`), the `\??\` prefix, Windows drive-relative paths (`C:foo`, `C:..\bar`, `C:`), or any
/// component naming a Windows reserved device name, or, on Windows, a `:` in a name, which names
/// an NTFS alternate data stream (`shot.png:hidden.png`), or a name ending in `.` or a space,
/// which Win32 strips, so a path-based open would name another file than the walk opened.
fn check_safe_path(path: &Path, raw: &str) -> Result<(), Refused> {
    let shown = path.as_os_str().to_string_lossy();
    let ambiguous = |part: Component| matches!(part, Component::Normal(n) if ambiguous_name(n));
    if has_double_leading_separator(&shown)
        || shown.starts_with("\\??\\")
        || is_drive_relative(shown.as_bytes())
        || shown.split(['/', '\\']).any(reserved_name)
        || (cfg!(windows) && path.components().any(ambiguous))
    {
        return Err(Refused::UnsafePath(raw.trim().to_string()));
    }
    Ok(())
}

/// A name Windows reads as another: with a `:` (a data stream) or ending in `.` or a space.
pub(super) fn ambiguous_name(name: &std::ffi::OsStr) -> bool {
    let name = name.as_encoded_bytes();
    name.contains(&b':') || matches!(name.last(), Some(b'.' | b' '))
}

fn has_dir_suffix(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    let trimmed = bytes.strip_suffix(b".").unwrap_or(bytes);
    trimmed.ends_with(b"/") || trimmed.ends_with(b"\\")
}

#[cfg(unix)]
enum Step {
    Root,
    Parent,
    Name(std::ffi::OsString),
}

#[cfg(unix)]
enum WalkError {
    NotFound,
    Refused(Refused),
}

#[cfg(unix)]
impl From<rustix::io::Errno> for WalkError {
    fn from(_: rustix::io::Errno) -> Self {
        Self::NotFound
    }
}

#[cfg(unix)]
impl From<Refused> for WalkError {
    fn from(err: Refused) -> Self {
        Self::Refused(err)
    }
}

#[cfg(unix)]
fn collect_steps(path: &Path) -> Vec<Step> {
    path.components()
        .filter_map(|part| match part {
            Component::RootDir => Some(Step::Root),
            Component::ParentDir => Some(Step::Parent),
            Component::Normal(name) => Some(Step::Name(name.to_os_string())),
            _ => None,
        })
        .collect()
}

#[cfg(unix)]
fn open_root() -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags};
    rustix::fs::open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

#[cfg(unix)]
fn open_dir_at(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    rustix::fs::openat(dir, name, flags, Mode::empty())
}

/// Opens `name` in `dir` only when it is a regular file: opening a device can act (a tape
/// rewinds, a terminal becomes the controlling one). A symlink fails here, as the open would, and
/// the caller follows it. The caller still checks the opened handle's type.
#[cfg(unix)]
pub(super) fn open_leaf_at(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    let stat = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(rustix::io::Errno::NOENT);
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    rustix::fs::openat(dir, name, flags, Mode::empty())
}

#[cfg(unix)]
struct WalkState<'a> {
    dir: std::os::fd::OwnedFd,
    ancestors: Vec<std::os::fd::OwnedFd>,
    cur: PathBuf,
    remaining_hops: usize,
    queue: std::collections::VecDeque<Step>,
    raw: &'a str,
    policy: &'a SensitivePolicy,
}

#[cfg(unix)]
fn planned_path(cur: &Path, queue: &std::collections::VecDeque<Step>) -> PathBuf {
    let mut path = cur.to_path_buf();
    for step in queue {
        match step {
            Step::Root => path = PathBuf::from("/"),
            Step::Parent => path.push(".."),
            Step::Name(part) => path.push(part),
        }
    }
    path
}

#[cfg(unix)]
fn follow_link(
    state: &mut WalkState<'_>,
    name: &std::ffi::OsStr,
    is_leaf: bool,
) -> Result<(), WalkError> {
    use std::os::unix::ffi::OsStrExt as _;
    let raw_target = rustix::fs::readlinkat(&state.dir, name, Vec::new())?;
    let target = Path::new(std::ffi::OsStr::from_bytes(raw_target.as_bytes()));
    if is_leaf && has_dir_suffix(target) {
        return Err(WalkError::NotFound);
    }
    let Some(remaining) = state.remaining_hops.checked_sub(1) else {
        return Err(WalkError::NotFound);
    };
    state.remaining_hops = remaining;
    check_safe_path(target, state.raw)?;
    for step in collect_steps(target).into_iter().rev() {
        state.queue.push_front(step);
    }
    state
        .policy
        .check_path(&planned_path(&state.cur, &state.queue))?;
    Ok(())
}

#[cfg(unix)]
fn open_unix_name(
    state: &mut WalkState<'_>,
    name: std::ffi::OsString,
) -> Result<Option<std::fs::File>, WalkError> {
    if state.queue.is_empty() {
        match open_leaf_at(&state.dir, &name) {
            Ok(fd) => {
                let file = std::fs::File::from(fd);
                return file
                    .metadata()
                    .is_ok_and(|m| m.is_file())
                    .then_some(Some(file))
                    .ok_or(WalkError::NotFound);
            }
            Err(_) => {
                follow_link(state, &name, true)?;
                return Ok(None);
            }
        }
    }
    match open_dir_at(&state.dir, &name) {
        Ok(next) => {
            let prev = std::mem::replace(&mut state.dir, next);
            state.ancestors.push(prev);
            state.cur.push(name);
        }
        Err(_) => follow_link(state, &name, false)?,
    }
    Ok(None)
}

#[cfg(unix)]
fn walk_unix_step(
    state: &mut WalkState<'_>,
    step: Step,
) -> Result<Option<std::fs::File>, WalkError> {
    match step {
        Step::Root => {
            state.dir = open_root()?;
            state.ancestors.clear();
            state.cur = PathBuf::from("/");
            Ok(None)
        }
        Step::Parent => {
            if let Some(parent) = state.ancestors.pop() {
                state.dir = parent;
                state.cur.pop();
            }
            Ok(None)
        }
        Step::Name(name) => open_unix_name(state, name),
    }
}

/// Traverses `path` component by component relative to pinned directory file descriptors using
/// `openat` with `O_NOFOLLOW`, validating every `readlinkat` target with [`check_safe_path`]
/// and [`SensitivePolicy::check_path`] before following it, and returns the opened regular file
/// handle directly.
#[cfg(unix)]
fn open_unix(path: &Path, raw: &str, policy: &SensitivePolicy) -> Result<std::fs::File, WalkError> {
    if has_dir_suffix(path) {
        return Err(WalkError::NotFound);
    }
    let mut state = WalkState {
        dir: open_root()?,
        ancestors: Vec::new(),
        cur: PathBuf::from("/"),
        remaining_hops: MAX_SYMLINK_DEPTH,
        queue: collect_steps(path).into(),
        raw,
        policy,
    };
    while let Some(step) = state.queue.pop_front() {
        if let Some(file) = walk_unix_step(&mut state, step)? {
            return Ok(file);
        }
    }
    Err(WalkError::NotFound)
}

#[cfg(unix)]
fn open_target(
    path: &Path,
    raw: &str,
    policy: &SensitivePolicy,
) -> Result<Option<std::fs::File>, Refused> {
    match open_unix(path, raw, policy) {
        Ok(file) => Ok(Some(file)),
        Err(WalkError::NotFound) => Ok(None),
        Err(WalkError::Refused(err)) => Err(err),
    }
}

#[cfg(windows)]
#[path = "image_path_windows.rs"]
mod windows;
#[cfg(windows)]
pub(super) use windows::expand_short_names;
#[cfg(windows)]
use windows::open_target;

/// Upstream's `_resolve_attachment_path`: quotes, `\ ` escapes, `file://` and a leading `~`
/// are undone, a relative path is taken from `cwd`, and only an existing regular file is returned.
/// Before anything touches it, [`Refused`]: 2 leading separators in any mix (`\\host\share`,
/// `\\?\`, `\\.\`, `//host`, `/\host`, `\/host`), the `\??\` prefix, a `file://` URL naming a
/// host, a drive-relative path, a reserved device name ([`reserved_name`]) in any component, a
/// sensitive credential directory/file/extension, an unknown user home directory, or a
/// symlink/junction targeting any of those.
#[cfg(test)]
pub(super) fn resolve(raw: &str, cwd: &Path) -> Result<Option<Found>, Refused> {
    let policy = SensitivePolicy::from_env(None)?;
    resolve_with(raw, cwd, &policy)
}

fn unquote_token(raw: &str) -> String {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix(['"', '\''])
        .and_then(|rest| rest.strip_suffix(&trimmed[..1]))
        .map_or(trimmed, str::trim);
    unquoted.replace("\\ ", " ")
}

fn parse_file_url(token: &str, raw: &str) -> Result<PathBuf, Refused> {
    let Ok(url) = url::Url::parse(token) else {
        return Ok(PathBuf::from(token));
    };
    if url
        .host_str()
        .is_some_and(|h| !matches!(h, "" | "localhost"))
    {
        return Err(Refused::UnsafePath(raw.trim().to_string()));
    }
    Ok(url.to_file_path().unwrap_or_else(|()| PathBuf::from(token)))
}

fn expand_tilde(token: &str) -> Option<PathBuf> {
    let rest = token.strip_prefix('~')?;
    let tail = rest
        .strip_prefix(['/', '\\'])
        .or_else(|| rest.is_empty().then_some(""))?;
    Some(home()?.join(tail.trim_start_matches(['/', '\\'])))
}

fn token_to_path(token: &str, raw: &str) -> Result<PathBuf, Refused> {
    if is_file_url(token) {
        return parse_file_url(token, raw);
    }
    Ok(expand_tilde(token).unwrap_or_else(|| PathBuf::from(token)))
}

pub(super) fn resolve_with(
    raw: &str,
    cwd: &Path,
    policy: &SensitivePolicy,
) -> Result<Option<Found>, Refused> {
    let token = unquote_token(raw);
    if token.is_empty() {
        return Ok(None);
    }
    // With no `HOME` or `USERPROFILE`, `~` stays as written.
    let path = token_to_path(&token, raw)?;
    check_safe_path(&path, raw)?;
    // A relative path takes the working folder's spelling, which may name a share.
    let path = cwd.join(path);
    check_safe_path(&path, raw)?;
    policy.check_path(&path)?;
    Ok(open_target(&path, raw, policy)?.map(|file| Found { path, file }))
}

/// Whether `name` is a Windows reserved device name (`CON`, `PRN`, `AUX`, `NUL`, `CONIN$`,
/// `CONOUT$`, `COM0` to `COM9`, `LPT0` to `LPT9`, and `COM` or `LPT` with a superscript 1, 2
/// or 3), in any case, with or without an extension or trailing spaces and dots. Refused on
/// every platform, so a path means the same file everywhere.
fn reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    let stem = stem.trim_end_matches([' ', '.']).to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let Some(port) = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
    else {
        return false;
    };
    let mut chars = port.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
    )
}

/// The user's home folder, as `~` names it. An empty `HOME` falls back to `USERPROFILE`.
pub(super) fn home() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .iter()
        .find_map(|key| std::env::var_os(key).filter(|home| !home.is_empty()))
        .map(PathBuf::from)
}

/// `Step::Parent` pops the pinned checked ancestor rather than following `..` after a rename,
/// and `Step::Root` clears pinned ancestors so a subsequent `Step::Parent` clamps at `/`.
#[cfg(all(test, unix))]
#[test]
fn parent_step_uses_pinned_ancestor_after_rename_and_clamps_at_root() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let work = cwd.join("work");
    let child = work.join("child");
    let secret = cwd.join(".ssh");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::create_dir_all(&secret).unwrap();
    std::fs::write(work.join("shot.png"), b"SAFE").unwrap();
    std::fs::write(secret.join("shot.png"), b"SECRET").unwrap();

    let policy = SensitivePolicy::new(std::slice::from_ref(&cwd), None).unwrap();
    let mut state = WalkState {
        dir: open_root().unwrap(),
        ancestors: Vec::new(),
        cur: PathBuf::from("/"),
        remaining_hops: MAX_SYMLINK_DEPTH,
        queue: collect_steps(&child.join("../shot.png")).into(),
        raw: "shot.png",
        policy: &policy,
    };
    while !matches!(state.queue.front(), Some(Step::Parent)) {
        let step = state.queue.pop_front().unwrap();
        assert!(matches!(walk_unix_step(&mut state, step), Ok(None)));
    }
    std::fs::rename(&child, secret.join("child")).unwrap();
    let parent = state.queue.pop_front().unwrap();
    assert!(matches!(walk_unix_step(&mut state, parent), Ok(None)));
    let leaf = state.queue.pop_front().unwrap();
    let file = walk_unix_step(&mut state, leaf)
        .ok()
        .flatten()
        .expect("pinned parent step opens safe leaf");
    assert_eq!(std::io::read_to_string(file).unwrap(), "SAFE");

    assert!(matches!(walk_unix_step(&mut state, Step::Root), Ok(None)));
    assert!(state.ancestors.is_empty());
    assert!(matches!(walk_unix_step(&mut state, Step::Parent), Ok(None)));
    assert_eq!(state.cur, Path::new("/"));
}
