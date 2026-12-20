//! `image.attach` and `image.detach`: an image the client names by a path on the gateway's
//! host, as the terminal UI and a desktop on the same machine send it, staged for the session's
//! next prompt; and a staged image taken back when the client removes it.
//!
//! `image.attach` serves only a connection with the host-read capability (`Conn::host_read`),
//! because it reads a host path the client names: a local-mode ticket connection, or a local
//! token connection to a gateway its client launched privately (the terminal UI's own gateway).
//! Network volumes the user has mounted (mapped drives, mounted shares) are read like local
//! ones; UNC and device paths are refused. The file is copied under `<home>/images` and checked
//! as `image.attach_bytes` checks bytes (signature and size), so the prompt sends what was
//! attached even if the file changes afterwards.
//!
//! `image.detach` serves any authenticated connection (matching `image.attach_bytes`), because it
//! removes only staged copies already queued on the named session under `<home>/images` and never
//! accesses arbitrary host paths.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Map, Value};

use super::host::{NOT_AVAILABLE, NOT_AVAILABLE_TEXT};
use super::session::{MAX_STAGED_BYTES, MAX_STAGED_IMAGES};
use super::{
    ready, Chat, Conn, Handler, Origin, Reply, Request, RpcError, ATTACHMENT_REQUIRED,
    IMAGE_INVALID, IMAGE_TOO_LARGE, IMAGE_UNSUPPORTED, IMAGE_WRITE_FAILED, INVALID_PARAMS,
    SESSION_NOT_FOUND,
};
use crate::attach::{stage_image_bytes, ImageError, StagedImage, MAX_IMAGE_BYTES};

#[path = "image_path.rs"]
mod path;

use path::{home, image_path, split_path_input, Found};

/// Why a candidate path was refused before any file contents were read.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refused {
    /// A network share, device namespace, drive-relative path, reserved device name, or
    /// ambiguous Windows spelling. Holds the client's token.
    UnsafePath(String),
    /// A sensitive credential directory, filename, or key/keystore extension. Never echoes
    /// secret target paths or file contents.
    SensitivePath,
    /// The user home directory could not be determined, or the candidate path could not be
    /// resolved cleanly against home-relative refusal rules.
    UnknownHome,
    /// The configured gateway home directory is not an absolute path.
    RelativeGatewayHome,
}

/// Credential and secret-store directories refused wherever they appear (consecutive
/// case-folded path components separated by `/`).
const SENSITIVE_DIRS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".azure",
    ".password-store",
    ".mozilla",
    ".config/gh",
    ".config/gcloud",
    ".config/google-chrome",
    ".config/chromium",
    ".config/bravesoftware",
    ".config/microsoft-edge",
    ".config/vivaldi",
    ".config/opera",
    ".local/share/keyrings",
    "library/cookies",
    "library/keychains",
    "library/safari",
    "library/application support/google",
    "library/application support/chromium",
    "library/application support/bravesoftware",
    "library/application support/microsoft edge",
    "library/application support/firefox",
    "appdata/roaming/microsoft/credentials",
    "appdata/roaming/microsoft/protect",
    "appdata/roaming/microsoft/crypto",
    "appdata/roaming/microsoft/vault",
    "appdata/roaming/gnupg",
    "appdata/roaming/gh",
    "appdata/roaming/gcloud",
    "appdata/roaming/1password",
    "appdata/roaming/bitwarden",
    "appdata/roaming/keepass",
    "appdata/roaming/mozilla",
    "appdata/local/microsoft/credentials",
    "appdata/local/microsoft/vault",
    "appdata/local/google/chrome",
    "appdata/local/microsoft/edge",
    "appdata/local/bravesoftware",
    "appdata/local/1password",
    "appdata/local/github cli",
];

/// Sensitive credential filenames refused anywhere on disk (matched case-insensitively on the
/// leaf component; `.env` and `.env.*` are also checked across all components).
const SENSITIVE_FILES: &[&str] = &[
    ".envrc",
    ".op.env",
    ".netrc",
    "_netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".git-credentials",
    ".dockercfg",
    ".credentials.json",
    "credentials",
    "credentials.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "authorized_keys",
    "auth.json",
    "auth.lock",
    "mcp_auth.json",
    "hub_token",
    "vault.json.enc",
    ".anthropic_oauth.json",
    ".nous_oauth.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth.json",
    "google_oauth_pending.json",
    "gateway-connections.json",
    "gateway-connection-tokens.json",
    "session-token",
    "oauth_creds.json",
    "cookies.sqlite",
    "logins.json",
    "key3.db",
    "key4.db",
    "login data",
    "secrets.json",
    "secrets.yaml",
    "secrets.yml",
    "service_account.json",
    "service-account.json",
];

/// Private key, certificate bundle, and password vault extensions refused anywhere on disk.
const SENSITIVE_EXTENSIONS: &[&str] =
    &["pem", "key", "p12", "pfx", "kdbx", "jks", "keystore", "ppk"];

/// Agent home directory names whose internal secret stores are refused whilst allowing normal
/// image staging folders (`images/`, `attachments/`).
const HERMES_AGENT_DIRS: &[&str] = &[".hermes", ".reformed-agent"];

/// Secret subdirectories refused beneath `.hermes`, `.reformed-agent`, or the active gateway
/// home (including nested profile directories).
const HERMES_SECRET_SUBDIRS: &[&str] = &[
    "auth",
    "mcp-tokens",
    "vault",
    "browser-profile",
    "pairing",
    "webapp",
    "whatsapp/session",
    "skills/.hub",
];

/// Sensitive home-relative paths that require a known user home directory to evaluate.
const HOME_SENSITIVE_SUBPATHS: &[&str] = &[
    ".bashrc",
    ".bash_profile",
    ".zshrc",
    ".zprofile",
    ".profile",
    ".gitconfig",
    ".bash_history",
    ".zsh_history",
    ".config/git/config",
    ".honcho/config.json",
    ".hindsight/config.json",
    ".hindsight/profiles",
];

/// Normalized home and active profile roots used to enforce fail-closed sensitive path checks.
pub(super) struct SensitivePolicy {
    homes: Vec<Vec<String>>,
    hermes_homes: Vec<Vec<String>>,
}

impl SensitivePolicy {
    /// Builds a policy from candidate user home directories and an optional active gateway home.
    /// Fails closed with [`Refused::UnknownHome`] when no absolute user home directory is known,
    /// or [`Refused::RelativeGatewayHome`] when a configured gateway home is not absolute.
    pub(super) fn new(user_homes: &[PathBuf], hermes_home: Option<&Path>) -> Result<Self, Refused> {
        let homes = expand_roots(user_homes);
        if homes.is_empty() {
            return Err(Refused::UnknownHome);
        }
        let hermes_homes = match hermes_home {
            Some(path) => {
                let roots = expand_roots(&[path.to_path_buf()]);
                if roots.is_empty() {
                    return Err(Refused::RelativeGatewayHome);
                }
                roots
            }
            None => Vec::new(),
        };
        Ok(Self {
            homes,
            hermes_homes,
        })
    }

    pub(super) fn from_env(hermes_home: Option<&Path>) -> Result<Self, Refused> {
        let homes: Vec<PathBuf> = [home(), os_home_dir()].into_iter().flatten().collect();
        Self::new(&homes, hermes_home)
    }

    /// Refuses `path` if it is not absolute or if either its raw or lexically folded components
    /// match a sensitive credential directory, filename, extension, or protected home subpath.
    /// On Windows, also checks the 8.3-expanded form (`GetLongPathNameW`, without following
    /// symlinks) so short-name aliases like `RUNNER~1` match canonical home and secret prefixes.
    pub(super) fn check_path(&self, path: &Path) -> Result<(), Refused> {
        if !path.is_absolute() {
            return Err(Refused::UnknownHome);
        }
        self.check_lexical_path(path)?;
        #[cfg(windows)]
        if let Some(expanded) = path::expand_short_names(path) {
            self.check_lexical_path(&expanded)?;
        }
        Ok(())
    }

    fn check_lexical_path(&self, path: &Path) -> Result<(), Refused> {
        let (raw_normals, folded, root_len) = fold_parts(path);
        let folded_normals = &folded[root_len..];
        let leaf = folded_normals.last().is_some_and(|n| is_sensitive_leaf(n));
        let in_home = self.homes.iter().any(|h| {
            folded
                .strip_prefix(h.as_slice())
                .is_some_and(|rel| HOME_SENSITIVE_SUBPATHS.iter().any(|s| matches_at(rel, s)))
        });
        let in_hermes = self.hermes_homes.iter().any(|hh| {
            folded
                .strip_prefix(hh.as_slice())
                .is_some_and(|rel| HERMES_SECRET_SUBDIRS.iter().any(|s| has_pattern(rel, s)))
        });
        if has_sensitive_dir(&raw_normals)
            || has_sensitive_dir(folded_normals)
            || leaf
            || in_home
            || in_hermes
        {
            return Err(Refused::SensitivePath);
        }
        Ok(())
    }
}

#[cfg(unix)]
fn os_home_for_uid(uid: libc::uid_t) -> Option<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt as _;

    // SAFETY: `passwd` is a C struct populated by `getpwuid_r` before its fields are read.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0u8; 16_384];
    let mut result = std::ptr::null_mut();
    // SAFETY: pointers refer to live local buffers and `buf.len()` matches `buf`'s capacity.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            &mut pwd,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
        return None;
    }
    // SAFETY: `getpwuid_r` succeeded with non-null `pw_dir` pointing to a NUL-terminated path in `buf`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let bytes = unsafe { CStr::from_ptr(pwd.pw_dir) }.to_bytes();
    (!bytes.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(bytes)))
}

/// The OS account home directory, used alongside `HOME`/`USERPROFILE` so stripped environments
/// still protect the real user home on Unix (via `getpwuid_r`) and Windows (`std::env::home_dir`).
fn os_home_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        os_home_for_uid(unsafe { libc::geteuid() })
    }
    #[cfg(not(unix))]
    {
        std::env::home_dir()
    }
}

fn fold_text(text: &str) -> String {
    text.chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()
}

fn fold_parts(path: &Path) -> (Vec<String>, Vec<String>, usize) {
    let (mut raw, mut folded, mut root_len) = (Vec::new(), Vec::new(), 0usize);
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if folded.len() > root_len {
                    folded.pop();
                }
            }
            Component::Normal(name) => {
                let part = fold_text(&name.to_string_lossy());
                raw.push(part.clone());
                folded.push(part);
            }
            Component::Prefix(_) | Component::RootDir => {
                let text = component.as_os_str().to_string_lossy();
                folded.push(fold_text(text.strip_prefix("\\\\?\\").unwrap_or(&text)));
                root_len = folded.len();
            }
        }
    }
    (raw, folded, root_len)
}

fn expand_roots(roots: &[PathBuf]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for root in roots {
        if !root.is_absolute() {
            continue;
        }
        out.push(fold_parts(root).1);
        #[cfg(windows)]
        if let Some(long) = path::expand_short_names(root) {
            out.push(fold_parts(&long).1);
        }
        if let (Some(parent), Ok(target)) = (root.parent(), std::fs::read_link(root)) {
            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                out.push(fold_parts(&canon_parent.join(target)).1);
            }
        }
        if let Ok(canon) = std::fs::canonicalize(root) {
            out.push(fold_parts(&canon).1);
        }
    }
    out
}

fn matches_at(parts: &[String], pattern: &str) -> bool {
    let mut iter = parts.iter();
    pattern
        .split('/')
        .all(|expected| iter.next().is_some_and(|actual| actual == expected))
}

fn has_pattern(parts: &[String], pattern: &str) -> bool {
    (0..parts.len()).any(|start| matches_at(&parts[start..], pattern))
}

fn has_hermes_secret_dir(normals: &[String]) -> bool {
    let mut iter = normals.iter();
    iter.any(|part| HERMES_AGENT_DIRS.contains(&part.as_str()))
        && HERMES_SECRET_SUBDIRS
            .iter()
            .any(|sub| has_pattern(iter.as_slice(), sub))
}

fn has_sensitive_dir(normals: &[String]) -> bool {
    normals
        .iter()
        .any(|part| part == ".env" || part.starts_with(".env."))
        || SENSITIVE_DIRS.iter().any(|dir| has_pattern(normals, dir))
        || has_hermes_secret_dir(normals)
}

fn is_sensitive_leaf(name: &str) -> bool {
    SENSITIVE_FILES.contains(&name)
        || name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| SENSITIVE_EXTENSIONS.contains(&ext))
}

pub(super) const METHODS: &[(&str, Handler)] =
    &[("image.attach", attach), ("image.detach", detach)];

/// Upstream's image extensions (`_IMAGE_EXTENSIONS`, hermes_cli/cli_terminal_input.py); the
/// bytes then decide whether the image is one the model is sent.
const IMAGE_EXTENSIONS: [&str; 10] = [
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tiff", "tif", "svg", "ico",
];

fn attach(req: Request) -> Reply {
    ready(in_place(|| {
        host_read_only(&req.conn)?;
        attach_now(&req.chat, &req.params)
    }))
}

fn detach(req: Request) -> Reply {
    ready(in_place(|| detach_now(&req.chat, &req.params)))
}

/// Runs `f`, which touches the disk, before the method returns, as `image.attach_bytes` does:
/// the connection takes its next request only after a method that answers at once, so an
/// image attached before a pipelined `prompt.submit` goes with that prompt.
fn in_place<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// `image.attach` reads a host path only for a connection with the host-read capability, and
/// refuses any other as the host methods do. Upstream has no such check; its gateway serves
/// only local clients.
fn host_read_only(conn: &Conn) -> Result<(), RpcError> {
    if conn.host_read && conn.origin == Origin::Local {
        return Ok(());
    }
    Err((NOT_AVAILABLE, NOT_AVAILABLE_TEXT.into()))
}

/// The `session_id` and non-empty `path` strings of `params`.
fn session_and_path(params: &Map<String, Value>) -> Result<(&str, &str), RpcError> {
    let Some(Value::String(id)) = params.get("session_id") else {
        return Err((INVALID_PARAMS, "session_id must be a string".into()));
    };
    let path = match params.get("path") {
        Some(Value::String(path)) => path.trim(),
        None | Some(Value::Null) => "",
        Some(_) => return Err((INVALID_PARAMS, "path must be a string".into())),
    };
    if path.is_empty() {
        return Err((ATTACHMENT_REQUIRED, "path required".into()));
    }
    Ok((id, path))
}

fn session_full() -> RpcError {
    (
        IMAGE_TOO_LARGE,
        format!("a session holds at most {MAX_STAGED_IMAGES} images ({MAX_STAGED_BYTES} bytes)"),
    )
}

fn resolve_for_attach(raw: &str, hermes_home: &Path) -> Result<(Found, String), RpcError> {
    let cwd = std::env::current_dir()
        .map_err(|e| (IMAGE_WRITE_FAILED, format!("no working folder: {e}")))?;
    match image_path(raw, &cwd, Some(hermes_home)) {
        Ok(Some(found)) => Ok(found),
        Ok(None) => {
            let (token, _) = split_path_input(raw);
            Err((IMAGE_UNSUPPORTED, format!("image not found: {token}")))
        }
        Err(refused) => Err(refusal_error(refused)),
    }
}

fn refusal_error(refused: Refused) -> RpcError {
    let message = match refused {
        Refused::UnsafePath(token) => format!(
            "image path refused: network shares, device paths, drive-relative paths, \
             reserved device names and names ending in a dot or space are not read: {token}"
        ),
        Refused::SensitivePath => {
            "image path refused: sensitive credential directories and files are not read".into()
        }
        Refused::UnknownHome => {
            "image path refused: user home directory could not be determined".into()
        }
        Refused::RelativeGatewayHome => {
            "image path refused: gateway home directory must be configured as an absolute path"
                .into()
        }
    };
    (IMAGE_UNSUPPORTED, message)
}

fn attach_reply(name: &str, path: &Path, bytes: usize, remainder: &str, count: usize) -> Value {
    json!({
        "attached": true,
        "name": name,
        "path": path.display().to_string(),
        "bytes": bytes,
        "remainder": remainder,
        "text": if remainder.is_empty() {
            format!("[User attached image: {name}]")
        } else {
            remainder.to_string()
        },
        "count": count,
    })
}

fn attach_now(chat: &Chat, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let (id, raw) = session_and_path(params)?;
    let Some(session) = chat.lock_sessions().get(id).cloned() else {
        return Err((SESSION_NOT_FOUND, "session not found".into()));
    };
    let (found, remainder) = resolve_for_attach(raw, &chat.home)?;
    let name = supported_image_name(&found.path)?;
    if !session.has_room_for_image(0) {
        return Err(session_full());
    }
    let staged = stage_opened_image(&chat.home, found.file, &name)?;
    let (path, bytes) = (staged.path.clone(), staged.bytes);
    match session.stage_image(staged) {
        Ok(count) => Ok(attach_reply(&name, &path, bytes, &remainder, count)),
        Err(refused) => {
            let _ = std::fs::remove_file(&refused.path);
            Err(session_full())
        }
    }
}

fn supported_image_name(path: &Path) -> Result<String, RpcError> {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let supported = path.extension().is_some_and(|e| {
        IMAGE_EXTENSIONS.contains(&e.to_string_lossy().to_ascii_lowercase().as_str())
    });
    if !supported {
        return Err((IMAGE_UNSUPPORTED, format!("unsupported image: {name}")));
    }
    Ok(name)
}

fn map_stage_error(err: ImageError, name: &str) -> RpcError {
    match err {
        ImageError::Unsupported => (IMAGE_UNSUPPORTED, format!("unsupported image: {name}")),
        ImageError::TooLarge => (
            IMAGE_TOO_LARGE,
            format!("image larger than {MAX_IMAGE_BYTES} bytes"),
        ),
        ImageError::Invalid(message) => (IMAGE_INVALID, message),
        ImageError::Write(message) => (IMAGE_WRITE_FAILED, message),
    }
}

fn stage_opened_image(
    home: &Path,
    file: std::fs::File,
    name: &str,
) -> Result<StagedImage, RpcError> {
    let data =
        read_image(file).map_err(|e| (IMAGE_WRITE_FAILED, format!("cannot read {name}: {e}")))?;
    stage_image_bytes(&home.join("images"), &data).map_err(|err| map_stage_error(err, name))
}

/// The bytes of the already-opened regular file `file`, at most one byte past [`MAX_IMAGE_BYTES`]
/// (a file may report a smaller size than it reads), so staging refuses one too large.
fn read_image(file: std::fs::File) -> std::io::Result<Vec<u8>> {
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut data = Vec::new();
    file.take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut data)?;
    Ok(data)
}

fn detach_now(chat: &Chat, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let (id, raw) = session_and_path(params)?;
    let Some(session) = chat.lock_sessions().get(id).cloned() else {
        return Err((SESSION_NOT_FOUND, "session not found".into()));
    };
    let mut queued = session.images();
    let Some(index) = queued.iter().position(|image| image.path == Path::new(raw)) else {
        return Ok(json!({"detached": false, "count": queued.len()}));
    };
    // Each staged image is this gateway's own copy under `<home>/images`. Hold `queued` across
    // unlink so a concurrent attach or prompt cannot observe the slot free whilst removal fails.
    match std::fs::remove_file(&queued[index].path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err((
            IMAGE_WRITE_FAILED,
            format!("cannot remove staged image: {e}"),
        )),
        Ok(()) | Err(_) => {
            queued.remove(index);
            Ok(json!({"detached": true, "count": queued.len()}))
        }
    }
}

#[cfg(test)]
#[path = "images_tests.rs"]
mod tests;
