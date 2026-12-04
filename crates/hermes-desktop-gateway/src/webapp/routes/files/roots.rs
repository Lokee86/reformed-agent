use std::net::SocketAddr;
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::extract::ConnectInfo;
use axum::http::{Extensions, StatusCode};
use rustix::fs::{AtFlags, FileType, Stat, CWD};

use super::fs::{fd_real_path, open_dir_walk};
#[cfg(test)]
pub(crate) use super::roots_case::detect_refused_case_sensitivity;
pub(crate) use super::roots_case::{
    detect_case_sensitivity, relative_under, relative_under_pinned, same_root_prefix,
};
pub(crate) use super::roots_refused::{
    any_ancestor_refused_id, blocked_entry, has_refused_ancestor_id, is_refused_dev_ino,
    is_refused_entry, normalize_refused_entries, refresh_refused, unresolved_refusal_mode,
};
#[cfg(test)]
pub(crate) use super::roots_refused::{
    blocked_with, normalize_refused_with, trace_path, unresolved_refusal_with, NormalizedRefused,
};
use crate::webapp::api::{ApiError, Caller};

pub(crate) type DevIno = (i128, i128);

pub(crate) fn stat_id(st: &Stat) -> DevIno {
    (i128::from(st.st_dev), i128::from(st.st_ino))
}

/// Credential file names, matched case-insensitively wherever they sit (upstream's managed-file
/// list and home credential files, plus this gateway's own secret stores).
pub(crate) const SENSITIVE_FILES: [&str; 32] = [
    "auth.json",
    "auth.lock",
    "credentials",
    "config.yaml",
    ".anthropic_oauth.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
    "google_oauth.json",
    "webhook_subscriptions.json",
    ".op.env",
    "vault.key",
    "vault.json.enc",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".pgpass",
    ".dockercfg",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "gateway-connections.json",
    "gateway-connection-tokens.json",
    "session-token",
    "cookies",
    "cookies.sqlite",
    "logins.json",
    "key3.db",
    "key4.db",
    "login data",
];

/// Credential folders, matched as consecutive lower-case path components anywhere: browser
/// profiles (cookies, saved passwords), password stores and keyrings among them.
pub(crate) const SENSITIVE_DIRS: [&[&str]; 27] = [
    &[".ssh"],
    &[".aws"],
    &[".gnupg"],
    &[".kube"],
    &[".docker"],
    &[".azure"],
    &[".config", "gh"],
    &[".config", "gcloud"],
    &["mcp-tokens"],
    &["whatsapp", "session"],
    &[".mozilla"],
    &[".password-store"],
    &[".local", "share", "keyrings"],
    &[".config", "google-chrome"],
    &[".config", "chromium"],
    &[".config", "bravesoftware"],
    &[".config", "microsoft-edge"],
    &[".config", "vivaldi"],
    &[".config", "opera"],
    &["library", "cookies"],
    &["library", "keychains"],
    &["library", "safari"],
    &["library", "application support", "google"],
    &["library", "application support", "chromium"],
    &["library", "application support", "bravesoftware"],
    &["library", "application support", "microsoft edge"],
    &["library", "application support", "firefox"],
];

pub(crate) fn sensitive(path: &Path) -> bool {
    let parts: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect();
    let Some(name) = parts.last() else {
        return false;
    };
    let env_sensitive = parts.iter().enumerate().any(|(idx, part)| {
        part.starts_with(".env") && !(idx + 1 == parts.len() && part == ".env.example")
    });
    if env_sensitive || SENSITIVE_FILES.contains(&name.as_str()) {
        return true;
    }
    SENSITIVE_DIRS.iter().any(|seq| {
        parts
            .windows(seq.len())
            .any(|w| w.iter().zip(seq.iter()).all(|(a, b)| a == b))
    })
}

#[derive(Debug, PartialEq)]
pub(crate) enum Refusal {
    BadPath(&'static str),
    Outside,
    Sensitive,
    NotFound,
    NotADirectory,
    NotAFile,
    Denied,
    TooLarge,
}

impl From<Refusal> for ApiError {
    fn from(r: Refusal) -> Self {
        let (status, text) = match r {
            Refusal::BadPath(why) => (StatusCode::BAD_REQUEST, why),
            Refusal::Outside => (
                StatusCode::FORBIDDEN,
                "Outside the folders this Webapp may read",
            ),
            Refusal::Sensitive => (
                StatusCode::FORBIDDEN,
                "Access to sensitive files is not allowed",
            ),
            Refusal::NotFound => (StatusCode::NOT_FOUND, "Path not found"),
            Refusal::NotADirectory => (StatusCode::BAD_REQUEST, "Path is not a folder"),
            Refusal::NotAFile => (StatusCode::BAD_REQUEST, "Only regular files can be read"),
            Refusal::Denied => (StatusCode::FORBIDDEN, "Permission denied"),
            Refusal::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "File too large"),
        };
        ApiError(status, text.to_owned())
    }
}

/// An approved root directory, validated once and held open by descriptor.
#[derive(Clone, Debug)]
pub(crate) struct PinnedRoot {
    pub(crate) path: PathBuf,
    pub(crate) fd: Arc<OwnedFd>,
    pub(crate) case_insensitive: bool,
}

/// A refused directory or prefix: normalized path, optional `(st_dev, st_ino)` for existing
/// directories, and mount-level case sensitivity (defaulting to `true` when indeterminate).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RefusedEntry {
    pub(crate) path: PathBuf,
    pub(crate) dev_ino: Option<DevIno>,
    pub(crate) case_insensitive: bool,
    pub(crate) is_file: bool,
}

impl RefusedEntry {
    pub(crate) fn from_existing(path: PathBuf) -> Self {
        if let Some((fd, st)) = open_dir_walk(&path)
            .ok()
            .and_then(|fd| rustix::fs::fstat(&fd).ok().map(|st| (fd, st)))
        {
            return RefusedEntry {
                case_insensitive: detect_case_sensitivity(&fd, &path).unwrap_or(true),
                dev_ino: Some(stat_id(&st)),
                is_file: false,
                path,
            };
        }
        if let Ok(st) = rustix::fs::statat(CWD, &path, AtFlags::SYMLINK_NOFOLLOW) {
            if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile {
                let case_insensitive = path
                    .parent()
                    .and_then(|p| {
                        open_dir_walk(p)
                            .ok()
                            .and_then(|pfd| detect_case_sensitivity(&pfd, p))
                    })
                    .unwrap_or(true);
                return RefusedEntry {
                    case_insensitive,
                    dev_ino: Some(stat_id(&st)),
                    is_file: true,
                    path,
                };
            }
        }
        RefusedEntry {
            path,
            dev_ino: None,
            case_insensitive: true,
            is_file: false,
        }
    }
}

impl AsRef<Path> for RefusedEntry {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

/// Canonicalizes `raw` once, validates `check(&canon)`, opens it without following links, verifies
/// the open descriptor's real path matches `canon` and passes `check`, and detects mount case
/// sensitivity.
pub(crate) fn pin_and_validate_root(
    raw: &Path,
    check: impl Fn(&Path) -> bool,
) -> Option<PinnedRoot> {
    pin_and_validate_root_with(raw, check, || {})
}

pub(crate) fn pin_and_validate_root_with(
    raw: &Path,
    check: impl Fn(&Path) -> bool,
    after_check: impl FnOnce(),
) -> Option<PinnedRoot> {
    let canon = std::fs::canonicalize(raw).ok()?;
    if !check(&canon) {
        return None;
    }
    after_check();
    let fd = open_dir_walk(&canon).ok()?;
    let fd_real = fd_real_path(&fd)?;
    if fd_real != canon || !check(&fd_real) {
        return None;
    }
    let case_insensitive = detect_case_sensitivity(&fd, &canon).unwrap_or(false);
    Some(PinnedRoot {
        path: canon,
        fd: Arc::new(fd),
        case_insensitive,
    })
}

/// Where paths may resolve, and the trees refused inside them.
#[derive(Clone, Debug)]
pub(crate) struct Roots {
    pub allowed: Vec<PinnedRoot>,
    pub refused: Vec<RefusedEntry>,
    pub refuse_all: bool,
}

impl Roots {
    pub(crate) fn from_validated(allowed: Vec<PinnedRoot>, refused: &[PathBuf]) -> Self {
        let mut entries = Vec::new();
        let mut refuse_all = false;
        for r in refused {
            match normalize_refused_entries(r) {
                Some(list) => {
                    for entry in list {
                        if !entries.contains(&entry) {
                            entries.push(entry);
                        }
                    }
                }
                None => refuse_all = true,
            }
        }
        Roots {
            allowed,
            refused: entries,
            refuse_all,
        }
    }

    #[cfg(test)]
    pub(crate) fn new(allowed: &[PathBuf], refused: &[PathBuf]) -> Self {
        let pinned = allowed
            .iter()
            .filter_map(|p| pin_and_validate_root(p, |_| true))
            .collect();
        Self::from_validated(pinned, refused)
    }
}

/// A path resolved and checked: its pinned root descriptor, relative path, canonical path, mount
/// case sensitivity, refused entries and refused `(st_dev, st_ino)` list.
#[derive(Debug)]
pub(crate) struct Resolved {
    pub(crate) root: PathBuf,
    pub(crate) root_fd: Arc<OwnedFd>,
    pub(crate) rel: PathBuf,
    pub(crate) path: PathBuf,
    pub(crate) case_insensitive: bool,
    pub(crate) refused: Arc<Vec<RefusedEntry>>,
    pub(crate) refused_ids: Arc<Vec<DevIno>>,
}

fn parse_requested(raw: &str, home: Option<&Path>) -> Result<PathBuf, Refusal> {
    if raw.contains('\0') {
        return Err(Refusal::BadPath("Invalid path"));
    }
    let requested = if raw == "~" {
        home.ok_or(Refusal::BadPath("No home folder"))?
            .to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.ok_or(Refusal::BadPath("No home folder"))?
            .join(rest.trim_start_matches('/'))
    } else {
        PathBuf::from(raw)
    };
    if !requested.is_absolute() {
        return Err(Refusal::BadPath("Path must be absolute"));
    }
    if sensitive(&requested) {
        return Err(Refusal::Sensitive);
    }
    Ok(requested)
}

/// Expands `~`, requires an absolute path, canonicalises it and checks it against `roots` and
/// the sensitive lists (requested and resolved spellings both).
pub(crate) fn resolve(raw: &str, roots: &Roots, home: Option<&Path>) -> Result<Resolved, Refusal> {
    resolve_with_mode(raw, roots, home, None)
}

#[cfg(test)]
pub(crate) fn resolve_with(
    raw: &str,
    roots: &Roots,
    home: Option<&Path>,
    case_insensitive: bool,
) -> Result<Resolved, Refusal> {
    resolve_with_mode(raw, roots, home, Some(case_insensitive))
}

pub(crate) fn select_allowed_root<'a>(
    path: &Path,
    roots: &'a Roots,
    case_override: Option<bool>,
) -> Option<&'a PinnedRoot> {
    roots
        .allowed
        .iter()
        .filter(|r| {
            relative_under_pinned(path, &r.path, &*r.fd).is_some()
                || (case_override == Some(true) && same_root_prefix(path, &r.path, true))
        })
        .max_by_key(|r| r.path.as_os_str().len())
}

fn resolve_with_mode(
    raw: &str,
    roots: &Roots,
    home: Option<&Path>,
    case_override: Option<bool>,
) -> Result<Resolved, Refusal> {
    if roots.refuse_all {
        return Err(Refusal::Sensitive);
    }
    let Some(live_refused) = refresh_refused(&roots.refused) else {
        return Err(Refusal::Sensitive);
    };
    let requested = parse_requested(raw, home)?;
    let path = std::fs::canonicalize(&requested)
        .map_err(|err| unresolved_refusal_mode(&requested, roots, &err, case_override))?;
    if is_refused_entry(&path, &live_refused, case_override)
        || any_ancestor_refused_id(&path, None, &live_refused)
    {
        return Err(Refusal::Sensitive);
    }
    let (root, rel) = roots
        .allowed
        .iter()
        .filter_map(|r| relative_under_pinned(&path, &r.path, &*r.fd).map(|rel| (r, rel)))
        .max_by_key(|(r, _)| r.path.as_os_str().len())
        .ok_or(Refusal::Outside)?;
    let icase = case_override.unwrap_or(root.case_insensitive);
    let refused_case = case_override.or_else(|| icase.then_some(true));
    if blocked_entry(&path, &live_refused, refused_case)
        || any_ancestor_refused_id(&path, Some(&root.path), &live_refused)
    {
        return Err(Refusal::Sensitive);
    }
    let refused_ids = Arc::new(live_refused.iter().filter_map(|r| r.dev_ino).collect());
    Ok(Resolved {
        root: root.path.clone(),
        root_fd: Arc::clone(&root.fd),
        rel,
        path,
        case_insensitive: icase,
        refused: Arc::new(live_refused.into_owned()),
        refused_ids,
    })
}

pub(crate) fn io_refusal(err: &std::io::Error) -> Refusal {
    use rustix::io::Errno;
    match err.kind() {
        std::io::ErrorKind::NotFound => Refusal::NotFound,
        std::io::ErrorKind::PermissionDenied => Refusal::Denied,
        std::io::ErrorKind::NotADirectory => Refusal::NotADirectory,
        // `O_NOFOLLOW` meeting a link; std gives ELOOP no stable kind.
        _ => match Errno::from_io_error(err) {
            Some(Errno::LOOP) => Refusal::Outside,
            Some(Errno::NXIO | Errno::OPNOTSUPP) => Refusal::NotAFile,
            _ => Refusal::NotFound,
        },
    }
}

/// Browser and native callers on this machine only: the remote-mode token caller and any
/// non-loopback peer are refused (a missing peer address refuses too).
pub(crate) fn local_only(caller: Caller, peer: Option<SocketAddr>) -> Result<(), ApiError> {
    let local = peer.is_some_and(|p| match p.ip() {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or(v6.is_loopback(), |v4| v4.is_loopback()),
        ip => ip.is_loopback(),
    });
    match caller {
        Caller::Browser { .. } | Caller::Native if local => Ok(()),
        _ => Err(ApiError(
            StatusCode::FORBIDDEN,
            "File access is local only".into(),
        )),
    }
}

/// The connection's peer, as the listener recorded it.
pub(crate) fn peer(ext: &Extensions) -> Option<SocketAddr> {
    ext.get::<ConnectInfo<SocketAddr>>().map(|c| c.0)
}

/// System folders a configured working folder may neither be nor hold.
const SYSTEM_DIRS: [&str; 25] = [
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/home",
    "/lib",
    "/lib64",
    "/opt",
    "/proc",
    "/root",
    "/run",
    "/sbin",
    "/srv",
    "/sys",
    "/tmp",
    "/usr",
    "/var",
    "/Applications",
    "/Library",
    "/System",
    "/Users",
    "/Volumes",
    "/cores",
    "/private",
    "/private/tmp",
];

/// Kernel file systems: a root in one would expose `/proc/<pid>/environ` and the like.
const KERNEL_DIRS: [&str; 3] = ["/proc", "/sys", "/dev"];

/// System state (runtime secrets, configuration, root's home, service data), macOS's spellings
/// included: never a root, except a user's home that lies beneath `/var` (`/var/home/<user>`).
const STATE_DIRS: [&str; 6] = [
    "/run",
    "/etc",
    "/root",
    "/var",
    "/private/etc",
    "/private/var",
];

/// Whether the canonical working folder `dir` may be a root beside the home folder: never `/`, a
/// folder in a kernel file system or one at or beneath a system state folder (bar a home under
/// `/var`), and outside `home` never a folder that is or holds a system folder.
pub(crate) fn extra_root_allowed(dir: &Path, home: Option<&Path>) -> bool {
    if dir.parent().is_none() || KERNEL_DIRS.iter().any(|k| dir.starts_with(k)) {
        return false;
    }
    let in_var_home = home.is_some_and(|h| h.starts_with("/var") && dir.starts_with(h));
    if STATE_DIRS.iter().any(|s| dir.starts_with(s)) && !in_var_home {
        return false;
    }
    if home.is_some_and(|h| dir.starts_with(h)) {
        return true;
    }
    !SYSTEM_DIRS.iter().any(|s| Path::new(s).starts_with(dir))
}

/// Whether the canonical `$HOME` folder `dir` may be a root: same rules as
/// [`extra_root_allowed`], admitting a user home beneath `/var/home/<user>` without admitting
/// `/var` or `/var/home` itself.
pub(crate) fn home_root_allowed(dir: &Path) -> bool {
    let var_home = (dir.starts_with("/var/home") && dir != Path::new("/var/home")).then_some(dir);
    extra_root_allowed(dir, var_home)
}

/// The roots `admit` builds from `$HOME`, the profile's working folder and the refused trees:
/// both `$HOME` and the working folder are pinned and validated once without re-canonicalization.
pub(crate) fn roots_for(user_home: Option<&Path>, cwd: &Path, refused: &[PathBuf]) -> Roots {
    let real_home = user_home.and_then(|h| pin_and_validate_root(h, home_root_allowed));
    let home_path = real_home.as_ref().map(|h| h.path.clone());
    let mut allowed: Vec<PinnedRoot> = real_home.into_iter().collect();
    allowed.extend(pin_and_validate_root(cwd, |d| {
        extra_root_allowed(d, home_path.as_deref())
    }));
    Roots::from_validated(allowed, refused)
}
