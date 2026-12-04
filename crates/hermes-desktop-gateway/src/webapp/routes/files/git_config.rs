use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::fd::OwnedFd;
use std::time::Instant;

use rustix::fs::{AtFlags, FileType, OFlags};

use super::fs::openat;
use super::git_validate::read_regular_fd;
use super::git_walk::validate_head_with_refused;
use super::roots::DevIno;

pub(crate) const CONFIG_MAX_BYTES: u64 = 256 * 1024;

fn has_dir(dir_fd: &OwnedFd, name: &str) -> bool {
    rustix::fs::statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW)
        .is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::Directory)
}

pub(crate) fn validate_git_dirs_ready(
    git_dir_fd: &OwnedFd,
    common_dir_fd: &OwnedFd,
    has_no_lazy_fetch: bool,
    refused_ids: &[DevIno],
    deadline: Instant,
) -> Option<BTreeSet<String>> {
    if Instant::now() >= deadline
        || !validate_head_with_refused(git_dir_fd, refused_ids)
        || !has_dir(common_dir_fd, "objects")
        || !(has_dir(common_dir_fd, "refs") || has_dir(common_dir_fd, "reftable"))
    {
        return None;
    }
    let mut drivers = BTreeSet::new();
    validate_config_file(
        common_dir_fd,
        "config",
        refused_ids,
        has_no_lazy_fetch,
        &mut drivers,
    )?;
    validate_config_file(
        git_dir_fd,
        "config.worktree",
        refused_ids,
        has_no_lazy_fetch,
        &mut drivers,
    )?;
    (Instant::now() < deadline).then_some(drivers)
}

pub(crate) fn validate_config_file(
    dir_fd: &OwnedFd,
    name: &str,
    refused_ids: &[DevIno],
    has_no_lazy_fetch: bool,
    drivers: &mut BTreeSet<String>,
) -> Option<()> {
    let fd = match openat(
        dir_fd,
        OsStr::new(name),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
    ) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(()),
        Ok(fd) => fd,
        Err(_) => return None,
    };
    let bytes = read_regular_fd(fd, None, refused_ids, CONFIG_MAX_BYTES)?;
    validate_config_bytes(&bytes, has_no_lazy_fetch, drivers)
}

pub(crate) fn validate_config_bytes(
    bytes: &[u8],
    has_no_lazy_fetch: bool,
    drivers: &mut BTreeSet<String>,
) -> Option<()> {
    if bytes.contains(&0) {
        return None;
    }
    let mut section: Option<(Vec<u8>, Option<Vec<u8>>)> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        skip_ws_and_comments(bytes, &mut i);
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'[' {
            let parsed = parse_section_header(bytes, &mut i)?;
            if matches!(parsed.0.as_slice(), b"include" | b"includeif") {
                return None;
            }
            section = Some(parsed);
            continue;
        }
        let (sec, sub) = section.as_ref()?;
        let (key, val) = parse_config_entry(bytes, &mut i)?;
        check_config_entry(
            sec,
            sub.as_deref(),
            &key,
            val.as_deref(),
            has_no_lazy_fetch,
            drivers,
        )?;
    }
    Some(())
}

fn skip_ws_and_comments(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() {
        let b = bytes[*i];
        if b.is_ascii_whitespace() {
            *i += 1;
        } else if b == b'#' || b == b';' {
            skip_to_eol(bytes, i);
        } else {
            break;
        }
    }
}

fn skip_horiz_ws(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() {
        if matches!(bytes[*i], b' ' | b'\t') {
            *i += 1;
        } else if bytes[*i] == b'\\' && *i + 1 < bytes.len() && bytes[*i + 1] == b'\n' {
            *i += 2;
        } else if bytes[*i] == b'\\' && *i + 2 < bytes.len() && &bytes[*i + 1..*i + 3] == b"\r\n" {
            *i += 3;
        } else {
            break;
        }
    }
}

fn skip_section_spaces(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() && matches!(bytes[*i], b' ' | b'\t') {
        *i += 1;
    }
}

fn split_section_name(raw_sec: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
    match raw_sec.iter().position(|&b| b == b'.') {
        Some(dot) => (
            raw_sec[..dot].iter().map(u8::to_ascii_lowercase).collect(),
            Some(
                raw_sec[dot + 1..]
                    .iter()
                    .map(u8::to_ascii_lowercase)
                    .collect(),
            ),
        ),
        None => (raw_sec.iter().map(u8::to_ascii_lowercase).collect(), None),
    }
}

fn parse_section_header(bytes: &[u8], i: &mut usize) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    *i += 1;
    let start = *i;
    while *i < bytes.len()
        && (bytes[*i].is_ascii_alphanumeric() || matches!(bytes[*i], b'-' | b'.'))
    {
        *i += 1;
    }
    if *i == start {
        return None;
    }
    let (sec, mut sub) = split_section_name(&bytes[start..*i]);
    skip_section_spaces(bytes, i);
    if bytes.get(*i) == Some(&b'"') {
        if sub.is_some() {
            return None;
        }
        sub = Some(parse_quoted_subsection(bytes, i)?);
        skip_section_spaces(bytes, i);
    }
    if bytes.get(*i) != Some(&b']') {
        return None;
    }
    *i += 1;
    while *i < bytes.len() && matches!(bytes[*i], b' ' | b'\t' | b'\r') {
        *i += 1;
    }
    if bytes
        .get(*i)
        .is_some_and(|b| !matches!(b, b'\n' | b'#' | b';'))
    {
        return None;
    }
    Some((sec, sub))
}

fn parse_quoted_subsection(bytes: &[u8], i: &mut usize) -> Option<Vec<u8>> {
    *i += 1;
    let mut out = Vec::new();
    while *i < bytes.len() {
        match bytes[*i] {
            b'"' => {
                *i += 1;
                return Some(out);
            }
            b'\\' => {
                *i += 1;
                let esc = *bytes.get(*i)?;
                if matches!(esc, b'\n' | b'\r') {
                    return None;
                }
                out.push(esc);
                *i += 1;
            }
            b'\n' | b'\r' => return None,
            b => {
                out.push(b);
                *i += 1;
            }
        }
    }
    None
}

fn parse_config_entry(bytes: &[u8], i: &mut usize) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let start = *i;
    if !bytes.get(*i)?.is_ascii_alphabetic() {
        return None;
    }
    while *i < bytes.len() && (bytes[*i].is_ascii_alphanumeric() || bytes[*i] == b'-') {
        *i += 1;
    }
    let key: Vec<u8> = bytes[start..*i]
        .iter()
        .map(u8::to_ascii_lowercase)
        .collect();
    skip_horiz_ws(bytes, i);
    if *i >= bytes.len() || matches!(bytes[*i], b'\n' | b'\r' | b'#' | b';') {
        return Some((key, None));
    }
    if bytes[*i] != b'=' {
        return None;
    }
    *i += 1;
    skip_horiz_ws(bytes, i);
    Some((key, Some(parse_config_value(bytes, i)?)))
}

fn decode_value_escape(bytes: &[u8], i: &mut usize, out: &mut Vec<u8>) -> Option<()> {
    if bytes.get(*i + 1) == Some(&b'\n') {
        *i += 2;
        return Some(());
    }
    if *i + 2 < bytes.len() && &bytes[*i + 1..*i + 3] == b"\r\n" {
        *i += 3;
        return Some(());
    }
    let decoded = match *bytes.get(*i + 1)? {
        b'n' => b'\n',
        b't' => b'\t',
        b'b' => 0x08,
        esc @ (b'\\' | b'"') => esc,
        _ => return None,
    };
    out.push(decoded);
    *i += 2;
    Some(())
}

fn skip_to_eol(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() && bytes[*i] != b'\n' {
        *i += 1;
    }
}

fn parse_config_value(bytes: &[u8], i: &mut usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut trimmed_len = 0usize;
    let mut in_quotes = false;
    while *i < bytes.len() {
        match bytes[*i] {
            b'\\' => {
                let before = out.len();
                decode_value_escape(bytes, i, &mut out)?;
                if out.len() > before {
                    trimmed_len = out.len();
                }
            }
            b'"' => {
                in_quotes = !in_quotes;
                trimmed_len = out.len();
                *i += 1;
            }
            b'\n' => {
                if in_quotes {
                    return None;
                }
                *i += 1;
                break;
            }
            b'#' | b';' if !in_quotes => {
                skip_to_eol(bytes, i);
                break;
            }
            b'\r' if !in_quotes && bytes.get(*i + 1) == Some(&b'\n') => {
                *i += 2;
                break;
            }
            b => {
                out.push(b);
                if in_quotes || !matches!(b, b' ' | b'\t') {
                    trimmed_len = out.len();
                }
                *i += 1;
            }
        }
    }
    (!in_quotes).then(|| {
        out.truncate(trimmed_len);
        out
    })
}

pub(crate) fn parse_git_bool(value: Option<&[u8]>) -> Option<bool> {
    let Some(raw) = value else {
        return Some(true);
    };
    let lower: Vec<u8> = raw.iter().map(u8::to_ascii_lowercase).collect();
    match lower.as_slice() {
        b"true" | b"yes" | b"on" => Some(true),
        b"false" | b"no" | b"off" | b"" => Some(false),
        other => std::str::from_utf8(other)
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .map(|n| n != 0),
    }
}

fn reject_tilde_user(value: Option<&[u8]>) -> bool {
    let Some(val) = value else {
        return false;
    };
    let path = val.strip_prefix(b":(optional)").unwrap_or(val);
    path.len() > 1 && path[0] == b'~' && path[1] != b'/'
}

pub(crate) fn check_config_entry(
    section: &[u8],
    _subsection: Option<&[u8]>,
    key: &[u8],
    value: Option<&[u8]>,
    has_no_lazy_fetch: bool,
    _drivers: &mut BTreeSet<String>,
) -> Option<()> {
    if reject_tilde_user(value) {
        return None;
    }
    match (section, key) {
        (
            b"include" | b"includeif" | b"filter" | b"credential" | b"notes" | b"gpg" | b"protocol"
            | b"extensions" | b"alias",
            _,
        ) => None,
        (
            b"core",
            b"worktree"
            | b"excludesfile"
            | b"attributesfile"
            | b"alternaterefscommand"
            | b"commentfile"
            | b"hookspath"
            | b"fsmonitor"
            | b"pager"
            | b"editor"
            | b"sshcommand"
            | b"askpass",
        ) => None,
        (b"diff", b"orderfile" | b"external" | b"textconv" | b"command")
        | (b"commit", b"template")
        | (b"blame", b"ignorerevsfile")
        | (b"mailmap", b"file" | b"blob")
        | (b"merge", b"driver") => None,
        (b"core", b"bare") => (parse_git_bool(value) == Some(false)).then_some(()),
        (b"remote", b"promisor" | b"partialclonefilter") => has_no_lazy_fetch.then_some(()),
        _ => Some(()),
    }
}
