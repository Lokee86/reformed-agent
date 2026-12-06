//! The plugin sources the record accepts. Git's own URL parsing has corners
//! where the host it connects to is not the one a reader sees, so only a small
//! plain grammar is accepted and the source is rebuilt from its parts: the
//! rebuilt string is what git is given and what is recorded.

use std::path::{Component, Path};

const REFUSED: &str = "the source is refused: give https://host/path, ssh://[user@]host[:port]/path, [user@]host:path or an absolute folder path, using letters, digits and . _ - ~ / only";
const CREDENTIALS: &str = "the source is refused: it holds a user name, password or token; leave it out and use a git credential helper or an SSH key";
const DRIVE: &str = "the source is refused: a one-letter host is a drive path to git on Windows; use ssh://host/path";

/// `source` in its one accepted spelling: an absolute folder path as it is;
/// `https://<host>[:<port>]/<path>`; `ssh://[<user>@]<host>[:<port>]/<path>`;
/// or `[<user>@]<host>:<path>`. Scheme and host are lower-cased and a port is
/// written as a plain number. A password, or any user name in an `https` URL,
/// is refused rather than removed, as is anything outside the grammar and a
/// one-letter host in the last form, which git on Windows reads as a drive.
pub fn canonical_source(source: &str) -> Result<String, String> {
    if plain_absolute(source) {
        return Ok(source.to_string());
    }
    let (scheme, rest) = match source.split_once("://") {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, source),
    };
    let rebuilt = match scheme.as_deref() {
        Some("https") => {
            let (authority, path) = rest.split_once('/').ok_or(REFUSED)?;
            if authority.contains('@') {
                return Err(CREDENTIALS.into());
            }
            format!("https://{}/{}", host_and_port(authority)?, path_part(path)?)
        }
        Some("ssh") => {
            let (authority, path) = rest.split_once('/').ok_or(REFUSED)?;
            let (user, host) = login(authority)?;
            format!("ssh://{user}{}/{}", host_and_port(host)?, path_part(path)?)
        }
        Some(_) => return Err(REFUSED.into()),
        None => {
            let (user, rest) = match rest.split_once('@') {
                Some((user, _)) if user.contains(':') => {
                    return Err(CREDENTIALS.into());
                }
                Some((user, rest)) => (format!("{}@", name(user)?), rest),
                None => (String::new(), rest),
            };
            let (host, path) = rest.split_once(':').ok_or(REFUSED)?;
            if host.len() == 1 {
                return Err(DRIVE.into());
            }
            format!("{user}{}:{}", host_name(host)?, path_part(path)?)
        }
    };
    Ok(rebuilt)
}

/// `[<user>@]<host>` of an `ssh://` URL, the user with its `@`.
fn login(authority: &str) -> Result<(String, &str), String> {
    match authority.split_once('@') {
        Some((user, _)) if user.contains(':') => Err(CREDENTIALS.into()),
        Some((user, host)) => Ok((format!("{}@", name(user)?), host)),
        None => Ok((String::new(), authority)),
    }
}

fn host_and_port(authority: &str) -> Result<String, String> {
    let Some((host, port)) = authority.split_once(':') else {
        return host_name(authority);
    };
    let port = (!port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit()))
        .then(|| port.parse::<u16>().ok())
        .flatten()
        .filter(|port| *port > 0)
        .ok_or(REFUSED)?;
    Ok(format!("{}:{port}", host_name(host)?))
}

/// Letters, digits, dots and hyphens, not starting or ending with either and
/// with no empty label; lower-cased.
fn host_name(host: &str) -> Result<String, String> {
    let plain = !host.is_empty()
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    plain
        .then(|| host.to_ascii_lowercase())
        .ok_or(REFUSED.into())
}

/// A user name: letters, digits, dots, underscores and hyphens, not starting
/// with a hyphen.
fn name(user: &str) -> Result<&str, String> {
    let plain = !user.is_empty()
        && !user.starts_with('-')
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    plain.then_some(user).ok_or(REFUSED.into())
}

/// A repository path: letters, digits and `. _ - ~ /`, not empty, not
/// starting with a hyphen and with no `..` segment.
fn path_part(path: &str) -> Result<&str, String> {
    let plain = !path.is_empty()
        && !path.starts_with('-')
        && path.split('/').all(|segment| segment != "..")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-~/".contains(&b));
    plain.then_some(path).ok_or(REFUSED.into())
}

/// An absolute path with no `.` or `..` part.
pub(super) fn plain_absolute(path: &str) -> bool {
    let path = Path::new(path);
    path.is_absolute()
        && !path.to_string_lossy().chars().any(char::is_control)
        && path
            .components()
            .all(|part| !matches!(part, Component::CurDir | Component::ParentDir))
}
