//! Credential file protection — prevents tools from reading or writing
//! sensitive credential files, and scans content for leaked secrets.
//!
//! Requirement 22.3

use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use hermes_core::ToolError;
use regex::Regex;

// ---------------------------------------------------------------------------
// Protected file patterns
// ---------------------------------------------------------------------------

/// File name patterns that indicate credential / secret files.
/// Matched case-insensitively against the file name (not the full path).
const PROTECTED_FILE_NAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.production",
    ".env.development",
    ".env.staging",
    ".env.test",
    "credentials",
    "credentials.json",
    "secrets",
    "secrets.json",
    "secrets.yaml",
    "secrets.yml",
    "secret_key",
    "service-account",
    "service_account.json",
    "service-account.json",
    "gcloud-service-key.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".jks",
    ".keystore",
    ".pub", // SSH public keys — still sensitive in some contexts
];

/// Directory names that are always protected.
const PROTECTED_DIR_NAMES: &[&str] = &[".ssh", ".gnupg", ".aws", ".config/gcloud", ".kube"];

const WRITE_DENY_EXACT_ABSOLUTE: &[&str] = &[
    "/etc/hosts",
    "/etc/shadow",
    "/etc/passwd",
    "/etc/sudoers",
    "/private/etc/hosts",
    "/private/etc/passwd",
    "/private/etc/shadow",
    "/private/etc/sudoers",
];
const WRITE_DENY_PREFIX_ABSOLUTE: &[&str] = &[
    "/boot",
    "/etc/sudoers.d",
    "/etc/systemd",
    "/private/etc/ssh",
    "/private/etc/sudoers.d",
    "/private/var",
];
/// macOS temporary directories. `$TMPDIR` is under `/var/folders` and the
/// shared one is `/var/tmp`; `/var` is a symlink into `/private/var`, so the
/// resolved form of every temporary path would otherwise hit the
/// `/private/var` deny.
const WRITE_ALLOW_UNDER_DENIED_PREFIX: &[&str] = &["/private/var/folders", "/private/var/tmp"];
/// Device and kernel pseudo-filesystems: a write there drives a device or the
/// kernel rather than storing a file. Compared by `store_key`, so a case
/// spelling cannot step around them.
const WRITE_DENY_PSEUDO_FS: &[&str] = &["/dev", "/proc", "/sys"];
/// Ordinary tmpfs scratch under `/dev`. Compared exactly, as folding case
/// would widen an exemption; a link in it is judged by where it leads.
const WRITE_ALLOW_PSEUDO_FS: &str = "/dev/shm";
const WRITE_DENY_HOME_EXACT: &[&str] = &[
    ".netrc",
    ".bashrc",
    ".zshrc",
    ".profile",
    ".bash_profile",
    ".zprofile",
    ".npmrc",
    ".pypirc",
    ".pgpass",
];
/// Home files that claw migrate, import-agent and auth discovery read as
/// tokens, and the memory plugins' shared configs (an API key and the
/// endpoint it is sent to). Matched as stores are: by any case or stream
/// spelling, and where the file or a folder above it links.
const HOME_TOKEN_SOURCES: &[&str] = &[
    ".claude/.credentials.json",
    ".codex/auth.json",
    ".pi/agent/auth.json",
    ".hermes/auth.json",
    ".reformed-agent/auth.json",
    ".hermes/.anthropic_oauth.json",
    ".hermes/.nous_oauth.json",
    ".qwen/oauth_creds.json",
    ".honcho/config.json",
    ".hermes/honcho.json",
    ".hindsight/config.json",
];
/// Git's global configuration. A `url.<base>.insteadOf` or `core.sshCommand` planted here
/// steers every clone, the plugin installer's included, and can run a command. Matched as
/// stores are; Git's other files in `.config/git` stay writable.
const HOME_GIT_CONFIGS: &[&str] = &[".gitconfig", ".config/git/config"];
/// Home folders whose every file is a token source: the Hindsight plugin
/// writes `<name>.env` here with the LLM key and base URL its local daemon
/// starts with. Matched as stores are.
const HOME_TOKEN_FOLDERS: &[&str] = &[".hindsight/profiles"];
/// Memory plugin configs under each profile's Hermes home, matched as
/// `HOME_TOKEN_SOURCES` are. The plugins and `hermes memory setup` write them
/// without the file tools.
const HERMES_HOME_TOKEN_SOURCES: &[&str] = &[
    "honcho.json",
    "hindsight/config.json",
    "openviking.json",
    "mem0.json",
    "supermemory.json",
    "contextlattice.json",
];
const WRITE_DENY_HOME_PREFIX: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".azure",
    ".config/gh",
];
/// The files this fork writes in `auth/`.
const AUTH_STORE_FILES: &[&str] = &[
    "tokens.json",
    "pool.json",
    "provenance.key",
    "google_oauth.json",
];

/// A key for comparing a path with a store: each component folded to lower
/// case and cut at its first `:`, so the spellings that a case-insensitive
/// file system (Windows, macOS) or an NTFS stream suffix (`::$DATA`,
/// `:name`) give the same file match. On a case-sensitive file system this
/// also denies the few names that differ from a store only in case.
fn store_key(path: &Path) -> PathBuf {
    path.components()
        .map(|component| match component {
            Component::Normal(name) => {
                // Upper then lower case folds the forms APFS folds,
                // such as the long s.
                let name: String = name
                    .to_string_lossy()
                    .chars()
                    .flat_map(char::to_uppercase)
                    .flat_map(char::to_lowercase)
                    .collect();
                match name.split(':').next() {
                    Some(stem) if !stem.is_empty() => stem.to_string(),
                    _ => name,
                }
                .into()
            }
            other => other.as_os_str().to_ascii_lowercase(),
        })
        .collect()
}

/// Credential stores under each profile's Hermes home, each denied with
/// everything below it: provider keys (`.env`); the Nous OAuth token
/// (`auth.json`); the token store, credential pool, provenance key and Gemini
/// OAuth file (`auth/`); MCP server tokens (`mcp_auth.json`) and the skills
/// hub token (`hub_token`). A store, or a file in `auth/`, that links
/// elsewhere is denied where it points, too. `config.yaml` stays writable, as upstream keeps its
/// control files (upstream #45947). The plugin provenance record and its lock
/// are denied too: the file tools must not re-pin a plugin.
const WRITE_DENY_HERMES_HOME_PREFIX: &[&str] = &[
    ".env",
    "auth.json",
    "auth",
    "mcp_auth.json",
    "mcp-tokens",
    "hub_token",
    "plugin-provenance.json",
    "plugin-provenance.json.lock",
];

// ---------------------------------------------------------------------------
// Content secret patterns
// ---------------------------------------------------------------------------

static SECRET_PATTERNS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    vec![
        (
            "Private key",
            Regex::new(r"(?i)-----BEGIN (?:RSA |EC |DSA )?PRIVATE KEY-----").unwrap(),
        ),
        (
            "API key (sk-)",
            Regex::new(r"\bsk-[a-zA-Z0-9]{20,}\b").unwrap(),
        ),
        (
            "API key (sk_live)",
            Regex::new(r"\bsk_live_[a-zA-Z0-9]{20,}\b").unwrap(),
        ),
        (
            "GitHub token",
            Regex::new(r"\bgh[ps]_[a-zA-Z0-9]{36,}\b").unwrap(),
        ),
        (
            "AWS access key",
            Regex::new(r"\bAKIA[0-9A-Z]{16}\b").unwrap(),
        ),
        (
            "AWS secret key",
            Regex::new(r"(?i)aws_secret_access_key\s*=\s*\S+").unwrap(),
        ),
        (
            "Google API key",
            Regex::new(r"\bAIza[0-9A-Za-z\-_]{35}\b").unwrap(),
        ),
        (
            "Slack token",
            Regex::new(r"\bxox[bpras]-[0-9a-zA-Z\-]{10,}\b").unwrap(),
        ),
        (
            "Telegram bot token",
            Regex::new(r"\b\d{8,12}:[A-Za-z0-9_-]{30,}\b").unwrap(),
        ),
        (
            "Stripe key",
            Regex::new(r"\b[rk]k_live_[0-9a-zA-Z]{24,}\b").unwrap(),
        ),
        (
            "JWT token",
            Regex::new(r"\beyJ[A-Za-z0-9-_]+\.eyJ[A-Za-z0-9-_]+\.[A-Za-z0-9-_]+\b").unwrap(),
        ),
        (
            "Password assignment",
            Regex::new(r"(?i)(?:password|passwd|pwd)\s*[:=]\s*\S+").unwrap(),
        ),
        (
            "Generic secret assignment",
            Regex::new(r"(?i)(?:secret|token|api_key|apikey|access_key)\s*[:=]\s*\S{8,}").unwrap(),
        ),
    ]
});

// ---------------------------------------------------------------------------
// CredentialGuard
// ---------------------------------------------------------------------------

/// Guards against reading or writing credential files and content containing secrets.
#[derive(Debug, Clone)]
pub struct CredentialGuard {
    /// Additional file name patterns to protect (case-insensitive glob).
    extra_protected_names: Vec<String>,
    /// If true, also block writes that contain detected secrets.
    scan_content: bool,
}

impl CredentialGuard {
    /// Create a new guard with default protected patterns and content scanning enabled.
    pub fn new() -> Self {
        Self {
            extra_protected_names: Vec::new(),
            scan_content: true,
        }
    }

    /// Create a guard that only checks file paths, not content.
    pub fn path_only() -> Self {
        Self {
            extra_protected_names: Vec::new(),
            scan_content: false,
        }
    }

    /// Add an extra protected file name pattern.
    pub fn with_extra_protected_name(mut self, name: &str) -> Self {
        self.extra_protected_names.push(name.to_lowercase());
        self
    }

    /// Check whether a file path refers to a protected credential file.
    pub fn is_protected_file(&self, path: &Path) -> bool {
        is_protected_file_with_extra(path, &self.extra_protected_names)
    }

    /// Check whether reading a file is allowed.
    ///
    /// Returns `Err(ToolError)` if the file is a protected credential file.
    pub fn check_read_access(&self, path: &Path) -> Result<(), ToolError> {
        if self.is_protected_file(path) {
            return Err(ToolError::ExecutionFailed(format!(
                "Access denied: '{}' is a protected credential file",
                path.display()
            )));
        }
        Ok(())
    }

    /// Check whether writing to a file is allowed.
    ///
    /// Returns `Err(ToolError)` if the target is a protected file or if the
    /// content contains detectable secrets (when content scanning is enabled).
    pub fn check_write_access(&self, path: &Path, content: &str) -> Result<(), ToolError> {
        if is_pseudo_fs_write(path) {
            return Err(ToolError::ExecutionFailed(format!(
                "Write denied: '{}' is a device or kernel pseudo-filesystem path. \
                 Use the terminal tool if you need to write to a device or kernel file.",
                path.display()
            )));
        }
        if is_write_denied(path) {
            return Err(ToolError::ExecutionFailed(format!(
                "Write denied: '{}' is a protected system or credential path",
                path.display()
            )));
        }

        // Check path first
        if self.is_protected_file(path) {
            return Err(ToolError::ExecutionFailed(format!(
                "Write denied: '{}' is a protected credential file",
                path.display()
            )));
        }

        // Optionally scan content for secrets
        if self.scan_content {
            if let Some(detection) = detect_secrets(content) {
                return Err(ToolError::ExecutionFailed(format!(
                    "Write denied: content contains detected secret ({})",
                    detection
                )));
            }
        }

        Ok(())
    }
}

impl Default for CredentialGuard {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Standalone helper functions
// ---------------------------------------------------------------------------

/// Check whether a file path refers to a protected credential file
/// (using the built-in pattern list only).
pub fn is_protected_file(path: &Path) -> bool {
    is_protected_file_with_extra(path, &[])
}

/// Check whether a file path is write-denied even if it is not a credential
/// file by name. This covers sensitive system files, shell profiles, package
/// manager credentials, Git's global configuration, the active Hermes home's
/// stores and the configured OAuth store. The path is
/// judged where the local backend writes it (`local_write_path`).
///
/// This guards the file tools only: the terminal tool (redirects, `cp`, `mv`,
/// `ln`) is outside it, as upstream's rule is defence in depth, not a boundary.
///
/// shortcut: the path is judged before the write, not at it, so a symlink
/// swapped in between is followed. Closing that needs the write itself to
/// open each component without following links (`openat` with `O_NOFOLLOW`).
pub fn is_write_denied(path: &Path) -> bool {
    let safe_root = std::env::var_os("HERMES_WRITE_SAFE_ROOT")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    judge_write(path, safe_root.as_deref())
}

/// `is_write_denied` without the `HERMES_WRITE_SAFE_ROOT` sandbox, for a
/// writer outside the file tools that follows a link a model could plant
/// (the memory tool): the safe root confines the file tools only.
pub fn is_link_target_write_denied(path: &Path) -> bool {
    judge_write(path, None)
}

/// `path` as an absolute path where the local backend writes it
/// (`resolve_path` in hermes-environments): `~` is the `HOME` or
/// `USERPROFILE` value as set, another relative path sits under a non-empty
/// `TERMINAL_CWD`, else under the process folder. A tool that writes a file
/// itself takes its path from here, so it judges and writes one file. None
/// for a `~user` path, which `is_write_denied` refuses.
pub fn local_write_path(path: &Path) -> Option<PathBuf> {
    let terminal_cwd = std::env::var_os("TERMINAL_CWD").filter(|cwd| !cwd.is_empty());
    let path = match terminal_cwd {
        Some(cwd) if path.is_relative() && !path.to_string_lossy().starts_with('~') => {
            PathBuf::from(cwd).join(path)
        }
        _ => path.to_path_buf(),
    };
    let backend_home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let path = expand_home(&path, backend_home.as_deref())?;
    Some(std::path::absolute(&path).unwrap_or(path))
}

/// Whether the write to `path` lands under `/dev`, `/proc` or `/sys`, as
/// written or as its links resolve, for a refusal that names the reason. A
/// path that cannot be judged is left to `is_write_denied`, which refuses it.
fn is_pseudo_fs_write(path: &Path) -> bool {
    local_write_path(path)
        .and_then(|path| path_forms(&path))
        .is_some_and(|forms| forms.iter().any(|form| is_pseudo_fs_form(form)))
}

fn is_pseudo_fs_form(form: &Path) -> bool {
    #[cfg(windows)]
    if is_windows_device_form(form) {
        return true;
    }
    let key = store_key(form);
    WRITE_DENY_PSEUDO_FS
        .iter()
        .any(|root| key.starts_with(store_key(Path::new(root))))
        && !form.starts_with(WRITE_ALLOW_PSEUDO_FS)
}

/// Windows device namespaces (`\\.\...`, `\\?\GLOBALROOT\...`, and other
/// non-disk/non-UNC `\\?\` namespaces) and reserved DOS device names (`CON`,
/// `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `COM1`..`9`, `LPT1`..`9`, with
/// any case, extension or NTFS stream suffix).
#[cfg(any(windows, test))]
fn is_windows_device_form(form: &Path) -> bool {
    let raw = form.to_string_lossy().replace('/', "\\");
    if raw.starts_with(r"\\.\") || raw == r"\\." || raw == r"\\?" {
        return true;
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        let is_disk = bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'\\');
        let is_unc = bytes
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"UNC\\"));
        if !is_disk && !is_unc {
            return true;
        }
    }
    raw.split('\\').any(is_dos_device_name)
}

#[cfg(any(windows, test))]
fn is_dos_device_name(component: &str) -> bool {
    let without_stream = component.split(':').next().unwrap_or(component);
    let stem = without_stream
        .split('.')
        .next()
        .unwrap_or(without_stream)
        .trim_end_matches(' ');
    if matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    matches!(prefix.to_ascii_uppercase().as_str(), "COM" | "LPT")
        && matches!(
            (chars.next(), chars.next()),
            (Some('1'..='9' | '\u{00B9}' | '\u{00B2}' | '\u{00B3}'), None)
        )
}

fn judge_write(path: &Path, safe_root: Option<&Path>) -> bool {
    let Some(path) = local_write_path(path) else {
        return true;
    };
    let account = dirs::home_dir();
    // On Windows the backend and sign-in discovery use HOME, else USERPROFILE,
    // but the known folder ignores both. Keep both roots protected.
    #[cfg(windows)]
    if let Some(home) = hermes_config::paths::env_home_dir() {
        let home = home.as_path();
        if Some(home) != account.as_deref()
            && is_expanded_write_denied(&path, Some(home), None, None, None)
        {
            return true;
        }
    }
    is_expanded_write_denied(
        &path,
        account.as_deref(),
        Some(hermes_config::hermes_home().as_path()),
        hermes_config::paths::auth_json_override().as_deref(),
        safe_root,
    )
}

/// `path` with a leading `~` or `~/` expanded once to `home`, as the local
/// backend does. None for a `~user` path: the backend expands it to that
/// account's home, which this guard does not look up, so it cannot be judged.
/// Other names after `~` are not user names, and the backend keeps them as
/// written.
fn expand_home(path: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let raw = path.to_string_lossy();
    if raw == "~" {
        return Some(home.unwrap_or(path).to_path_buf());
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = home {
            return Some(home.join(rest.trim_start_matches('/')));
        }
    }
    let is_tilde_user = raw.strip_prefix('~').is_some_and(|rest| {
        let user = rest.split('/').next().unwrap_or_default();
        !user.is_empty()
            && user
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    });
    (!is_tilde_user).then(|| path.to_path_buf())
}

/// `path` with `.` and `..` folded and repeated separators dropped, without
/// touching the filesystem.
fn fold_dots(path: &Path) -> PathBuf {
    let mut folded = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                folded.pop();
            }
            other => folded.push(other),
        }
    }
    folded
}

/// `path` as the write walks it: each component that exists is resolved
/// through its symlinks before the next is added, and `..` steps up from that
/// resolved place. A missing component is kept as written, since the write
/// creates it as a plain directory. None when a component is a symlink that
/// does not resolve, dangling or through a directory the write has yet to
/// create: its target cannot be judged before it exists.
fn resolve_components(path: &Path) -> Option<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            other => {
                resolved.push(other);
                match resolved.canonicalize() {
                    Ok(real) => resolved = real,
                    Err(_)
                        if resolved
                            .symlink_metadata()
                            .is_ok_and(|meta| meta.file_type().is_symlink()) =>
                    {
                        return None;
                    }
                    Err(_) => {}
                }
            }
        }
    }
    Some(resolved)
}

/// The 2 forms of `path` the guard judges: as written (made absolute and
/// folded) and as the filesystem resolves it. Path text and symlinks can then
/// not step around a rule. None when the path cannot be resolved.
fn path_forms(path: &Path) -> Option<[PathBuf; 2]> {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    Some([fold_dots(&absolute), resolve_components(&absolute)?])
}

/// `path_forms` for a path a rule names (a home, the Hermes `.env` or the safe
/// root), which is taken as written when it cannot be resolved: a write that
/// walks through it is refused anyway.
fn root_forms(root: &Path) -> [PathBuf; 2] {
    path_forms(root).unwrap_or_else(|| {
        let absolute = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
        let folded = fold_dots(&absolute);
        [folded.clone(), folded]
    })
}

/// Root-injected form for deterministic tests and callers that already know
/// the active profile/home roots.
pub fn is_write_denied_with_roots(
    path: &Path,
    home: Option<&Path>,
    hermes_home: Option<&Path>,
) -> bool {
    is_write_denied_with_roots_and_safe_root(path, home, hermes_home, None)
}

/// Root-injected form including the optional `HERMES_WRITE_SAFE_ROOT` sandbox.
/// Static system and credential denies always win over the safe-root allowance.
pub fn is_write_denied_with_roots_and_safe_root(
    path: &Path,
    home: Option<&Path>,
    hermes_home: Option<&Path>,
    safe_root: Option<&Path>,
) -> bool {
    match expand_home(path, home) {
        Some(expanded) => is_expanded_write_denied(&expanded, home, hermes_home, None, safe_root),
        None => true,
    }
}

/// `hermes_home` and every other profile home `--profile` can select: the
/// root home (the grandparent when `hermes_home` is itself a profile's
/// folder) and each folder in `<root>/profiles/` that a profile name selects.
/// As `--profile default` resolves it, any parent of a folder named
/// `profiles` counts as the root. The second value is `<root>/profiles/`
/// when it exists but cannot be listed in full, so a profile in it may be
/// missing from the list; the caller protects it whole.
fn profile_homes(hermes_home: &Path) -> (Vec<PathBuf>, Option<PathBuf>) {
    let root = match hermes_home.parent() {
        Some(parent) if parent.file_name() == Some("profiles".as_ref()) => {
            parent.parent().unwrap_or(parent)
        }
        _ => hermes_home,
    };
    let folder = root.join("profiles");
    let mut homes = vec![hermes_home.to_path_buf()];
    if !homes.contains(&root.to_path_buf()) {
        homes.push(root.to_path_buf());
    }
    match std::fs::read_dir(&folder) {
        Ok(entries) => collect_profile_homes(
            homes,
            folder,
            entries.map(|entry| entry.map(|e| (e.file_name(), e.path()))),
        ),
        Err(_) => (homes, folder.is_dir().then_some(folder)),
    }
}

fn collect_profile_homes(
    mut homes: Vec<PathBuf>,
    folder: PathBuf,
    entries: impl Iterator<Item = std::io::Result<(std::ffi::OsString, PathBuf)>>,
) -> (Vec<PathBuf>, Option<PathBuf>) {
    let mut listed = true;
    for entry in entries {
        let Ok((file_name, path)) = entry else {
            listed = false;
            continue;
        };
        let selectable = file_name
            .to_str()
            .is_some_and(|name| is_profile_name(&name.to_ascii_lowercase()));
        if selectable && path.is_dir() && !homes.contains(&path) {
            homes.push(path);
        }
    }
    (homes, (!listed).then_some(folder))
}

/// A name `--profile` accepts (upstream's `PROFILE_ID_RE`,
/// `^[a-z0-9][a-z0-9_-]{0,63}$`), after it folds the name to lower case.
fn is_profile_name(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// The credential stores and token sources under these roots, and under
/// every other profile home beside `hermes_home`, each with `true` for a
/// token source (one file) or `false` for a store (denied with everything
/// below it), and each one's link target as well, including a target that
/// does not exist yet. A profiles folder that cannot be listed counts as a
/// store.
fn credential_stores(
    home: Option<&Path>,
    hermes_home: Option<&Path>,
    auth_override: Option<&Path>,
) -> std::io::Result<Vec<(PathBuf, bool)>> {
    let (mut hermes_homes, unlisted) = hermes_home.map(profile_homes).unwrap_or_default();
    let mut unlisted_profiles: Vec<_> = unlisted.into_iter().collect();
    for previous in home
        .map(hermes_config::paths::protected_agent_homes)
        .transpose()?
        .unwrap_or_default()
    {
        if !hermes_homes.contains(&previous) {
            let (profiles, unlisted) = profile_homes(&previous);
            hermes_homes.extend(profiles);
            unlisted_profiles.extend(unlisted);
        }
    }
    let profile_stores = hermes_homes.iter().flat_map(|hermes_home| {
        // Include known stores even when the directory cannot be listed.
        let auth = hermes_home.join("auth");
        WRITE_DENY_HERMES_HOME_PREFIX
            .iter()
            .map(move |store| hermes_home.join(store))
            .chain(
                std::fs::read_dir(&auth)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|entry| entry.path()),
            )
            .chain(AUTH_STORE_FILES.iter().map(move |name| auth.join(name)))
    });
    let with_link = |store: PathBuf| {
        let target = hermes_config::resolve_symlink_target(&store);
        let linked = (target != store).then_some(target);
        std::iter::once(store).chain(linked)
    };
    let home_folders = home.into_iter().flat_map(|home| {
        HOME_TOKEN_FOLDERS
            .iter()
            .map(move |folder| home.join(folder))
    });
    let stores = auth_override
        .map(Path::to_path_buf)
        .into_iter()
        .chain(profile_stores)
        .chain(home_folders)
        .chain(unlisted_profiles)
        .flat_map(with_link)
        .map(|store| (store, false));
    let sources = home
        .into_iter()
        .flat_map(|home| {
            HOME_TOKEN_SOURCES
                .iter()
                .chain(HOME_GIT_CONFIGS)
                .map(move |source| home.join(source))
        })
        .chain(hermes_homes.iter().flat_map(|hermes_home| {
            HERMES_HOME_TOKEN_SOURCES
                .iter()
                .map(move |source| hermes_home.join(source))
        }))
        .flat_map(with_link)
        .map(|source| (source, true));
    Ok(stores.chain(sources).collect())
}

#[cfg(test)]
thread_local! {
    static GUARD_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SUBTREE_DIRS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(target_os = "linux")]
    static TEST_LINUX_MOUNTINFO: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Path judgements and set lookups made on this thread, for tests that bound
/// how many a delete makes.
#[cfg(test)]
pub(crate) fn guard_calls() -> usize {
    GUARD_CALLS.with(std::cell::Cell::get)
}

/// The protected paths, gathered once so that many deletes can be judged
/// without judging each file: the credential stores and token sources with
/// where each links, and the home files and folders the write rule names.
/// The fixed system paths (`/etc` and the like) are not included; a delete
/// these tools make stays inside the Hermes home or a temporary folder.
pub struct ProtectedPaths {
    /// Each path in both forms, its comparison key, and whether it is one
    /// file (`true`) or a folder protected with everything below it.
    members: Vec<(PathBuf, PathBuf, bool)>,
    incomplete: bool,
}

impl ProtectedPaths {
    /// The paths the file tools protect now: the account's home, the active
    /// Hermes home and a configured auth store.
    pub fn current() -> Self {
        Self::build(
            dirs::home_dir().as_deref(),
            Some(&hermes_config::hermes_home()),
            hermes_config::paths::auth_json_override().as_deref(),
        )
    }

    /// The paths under the given roots.
    pub fn with_roots(home: Option<&Path>, hermes_home: Option<&Path>) -> Self {
        Self::build(home, hermes_home, None)
    }

    /// These paths and another Hermes home's stores and sources.
    pub fn and_hermes_home(mut self, hermes_home: &Path) -> Self {
        let other = Self::build(None, Some(hermes_home), None);
        self.incomplete |= other.incomplete;
        self.members.extend(other.members);
        self
    }

    fn build(
        home: Option<&Path>,
        hermes_home: Option<&Path>,
        auth_override: Option<&Path>,
    ) -> Self {
        let Ok(mut paths) = credential_stores(home, hermes_home, auth_override) else {
            return Self {
                members: Vec::new(),
                incomplete: true,
            };
        };
        if let Some(home) = home {
            paths.extend(
                WRITE_DENY_HOME_EXACT
                    .iter()
                    .map(|name| (home.join(name), true)),
            );
            paths.extend(
                WRITE_DENY_HOME_PREFIX
                    .iter()
                    .map(|name| (home.join(name), false)),
            );
        }
        let members = paths
            .into_iter()
            .flat_map(|(path, exact)| {
                root_forms(&path).map(|form| {
                    let key = store_key(&form);
                    (form, key, exact)
                })
            })
            .collect();
        Self {
            members,
            incomplete: false,
        }
    }

    /// Both comparison keys of `path`, or None when a link in it does not
    /// resolve.
    fn keys(path: &Path) -> Option<[PathBuf; 2]> {
        #[cfg(test)]
        GUARD_CALLS.with(|calls| calls.set(calls.get() + 1));
        path_forms(path).map(|forms| forms.each_ref().map(|form| store_key(form)))
    }

    /// Whether `path` is itself protected: a token source, or in a store.
    /// A path with a link that does not resolve counts as protected.
    pub fn contains(&self, path: &Path) -> bool {
        if self.incomplete {
            return true;
        }
        let Some(keys) = Self::keys(path) else {
            return true;
        };
        self.members.iter().any(|(_, member, exact)| {
            keys.iter().any(|key| {
                if *exact {
                    key == member
                } else {
                    key.starts_with(member)
                }
            })
        })
    }

    /// A protected path that deleting `path` would remove: one at or below
    /// it, or the store it lies in. Decided from the paths alone, without
    /// reading the folder; a link inside it is not followed by the delete,
    /// so a store it points at is kept and is not counted.
    pub fn removed_by(&self, path: &Path) -> Option<PathBuf> {
        if self.incomplete {
            return Some(path.to_path_buf());
        }
        let Some(keys) = Self::keys(path) else {
            return Some(path.to_path_buf());
        };
        self.members
            .iter()
            .find(|(_, member, exact)| {
                keys.iter()
                    .any(|key| member.starts_with(key) || (!*exact && key.starts_with(member)))
            })
            .map(|(form, _, _)| form.clone())
    }
}

#[cfg(any(target_os = "linux", test))]
fn decode_mountinfo_path(raw: &str) -> PathBuf {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &bytes[i + 1..i + 4];
            if oct.iter().all(|b| (b'0'..=b'7').contains(b)) {
                let val = u16::from(oct[0] - b'0') * 64
                    + u16::from(oct[1] - b'0') * 8
                    + u16::from(oct[2] - b'0');
                if val <= 255 {
                    out.push(val as u8);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(out))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(&out).into_owned())
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_mounts(mountinfo: &str) -> Option<Vec<PathBuf>> {
    let mut mounts: Vec<PathBuf> = mountinfo
        .lines()
        .filter_map(|line| line.split_whitespace().nth(4))
        .map(decode_mountinfo_path)
        .collect();
    if mounts.is_empty() {
        return None;
    }
    mounts.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    Some(mounts)
}

#[cfg(target_os = "linux")]
fn read_linux_mounts() -> Option<Vec<PathBuf>> {
    #[cfg(test)]
    if let Some(override_text) = TEST_LINUX_MOUNTINFO.with(|cell| cell.borrow().clone()) {
        return parse_linux_mounts(&override_text);
    }
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    parse_linux_mounts(&mountinfo)
}

/// Whether `target_path` (the resolved path of a `links == 1` write) may name
/// a file inside `store_dir` under a spelling path checks did not see (such as
/// a UNC loopback share, cross-drive/subst prefix, macOS firmlink, Linux bind
/// mount, or a symlinked store root).
fn may_have_single_link_alias(
    target_path: &Path,
    store_dir: &Path,
    #[cfg(target_os = "linux")] linux_mounts: Option<&[PathBuf]>,
) -> bool {
    let Ok(canon_store) = std::fs::canonicalize(store_dir) else {
        return true;
    };
    if target_path.starts_with(&canon_store) {
        return true;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let disk_of = |p: &Path| match p.components().next() {
            Some(Component::Prefix(pre)) => match pre.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => Some(d.to_ascii_uppercase()),
                _ => None,
            },
            _ => None,
        };
        let Some(t_disk) = disk_of(target_path) else {
            return true;
        };
        disk_of(&canon_store) != Some(t_disk) || disk_of(store_dir) != Some(t_disk)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = canon_store;
        target_path.starts_with("/System/Volumes/")
            || target_path.starts_with("/Volumes/")
            || target_path.starts_with("/dev/")
    }
    #[cfg(target_os = "linux")]
    {
        if target_path.starts_with("/proc/") || target_path.starts_with("/dev/") {
            return true;
        }
        let Some(mounts) = linux_mounts else {
            return true;
        };
        let mp = |p: &Path| mounts.iter().find(|m| p.starts_with(m));
        if mp(target_path) != mp(&canon_store) {
            return true;
        }
        mounts
            .iter()
            .any(|m| m != &canon_store && m.starts_with(&canon_store))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = canon_store;
        true
    }
}

/// Whether `path` names, under another name, the same file as a protected
/// one: a credential store or token source, a file inside a store folder or
/// a protected home folder, or a home or system file the rule names. A hard
/// link made outside the file tools (the terminal's `ln`) gives such a file a
/// name the path rules cannot see, and a write through it changes the file in
/// place; so can another spelling of the same file (a Windows loopback share,
/// a bind mount). Tracks visited directory `(volume, file)` identities so
/// `auth/` overlap and bind-mount cycles cannot re-walk, and skips subtree
/// recursion on ordinary local `links == 1` writes without an alternate
/// spelling (whilst directory symlinks/junctions below protected roots remain
/// excluded by `entry.file_type().is_dir()`).
fn is_hard_link_to_protected_file(
    path: &Path,
    home: Option<&Path>,
    stores: Vec<(PathBuf, bool)>,
) -> bool {
    let Some(target) = hermes_config::file_identity(path) else {
        return false;
    };
    let exact_home_files = home.into_iter().flat_map(|home| {
        WRITE_DENY_HOME_EXACT
            .iter()
            .map(move |name| home.join(name))
    });
    let exact_system_files = WRITE_DENY_EXACT_ABSOLUTE.iter().map(PathBuf::from);
    let mut exact_files: Vec<PathBuf> = exact_home_files.chain(exact_system_files).collect();
    let mut pending: Vec<PathBuf> = home
        .into_iter()
        .flat_map(|home| {
            WRITE_DENY_HOME_PREFIX
                .iter()
                .map(move |name| home.join(name))
        })
        .collect();
    for (candidate, is_exact_file) in stores {
        if is_exact_file {
            exact_files.push(candidate);
        } else {
            pending.push(candidate);
        }
    }
    for file in exact_files {
        if hermes_config::file_identity(&file).is_some_and(|id| id.same_file(&target)) {
            return true;
        }
    }

    #[cfg(target_os = "linux")]
    let linux_mounts = if target.links < 2 {
        read_linux_mounts()
    } else {
        None
    };

    let mut seen_dirs: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();
    while let Some(protected) = pending.pop() {
        let Some(id) = hermes_config::file_identity(&protected) else {
            continue;
        };
        if id.same_file(&target) {
            return true;
        }
        if !protected.is_dir() {
            continue;
        }
        if target.links < 2
            && !may_have_single_link_alias(
                path,
                &protected,
                #[cfg(target_os = "linux")]
                linux_mounts.as_deref(),
            )
        {
            continue;
        }
        if !seen_dirs.insert((id.volume, id.file)) {
            continue;
        }
        #[cfg(test)]
        SUBTREE_DIRS_READ.with(|reads| reads.set(reads.get() + 1));
        // A folder's entries, links not followed; a file has none.
        for entry in std::fs::read_dir(&protected)
            .into_iter()
            .flatten()
            .flatten()
        {
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            let entry_path = entry.path();
            if is_dir {
                pending.push(entry_path);
            } else if hermes_config::file_identity(&entry_path)
                .is_some_and(|entry_id| entry_id.same_file(&target))
            {
                return true;
            }
        }
    }
    false
}

/// `is_write_denied_with_roots_and_safe_root` for a path whose `~` the caller
/// has already expanded, so it is not expanded a second time.
fn is_expanded_write_denied(
    path: &Path,
    home: Option<&Path>,
    hermes_home: Option<&Path>,
    auth_override: Option<&Path>,
    safe_root: Option<&Path>,
) -> bool {
    #[cfg(test)]
    GUARD_CALLS.with(|calls| calls.set(calls.get() + 1));
    let Some(forms) = path_forms(path) else {
        return true;
    };

    for form in &forms {
        // Windows makes a rooted path absolute by adding a drive. Compare the
        // rooted part with the system rules and keep the full path for home rules.
        #[cfg(windows)]
        let form = {
            use std::path::Prefix;
            let mut parts = form.components();
            match parts.next() {
                Some(Component::Prefix(prefix))
                    if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
                {
                    parts.as_path()
                }
                _ => form.as_path(),
            }
        };
        if is_pseudo_fs_form(form)
            || WRITE_DENY_EXACT_ABSOLUTE
                .iter()
                .any(|candidate| form == Path::new(candidate))
        {
            return true;
        }
        if WRITE_DENY_PREFIX_ABSOLUTE
            .iter()
            .any(|prefix| form.starts_with(prefix))
            && !WRITE_ALLOW_UNDER_DENIED_PREFIX
                .iter()
                .any(|allowed| form.starts_with(allowed))
        {
            return true;
        }
    }

    if let Some(home) = home {
        for home in root_forms(home) {
            for form in &forms {
                let Ok(rel) = form.strip_prefix(&home) else {
                    continue;
                };
                // Compared as stores are, so that another case or a stream suffix that names
                // the same file on macOS, Windows or NTFS is refused too.
                let rel = store_key(rel);
                if WRITE_DENY_HOME_EXACT
                    .iter()
                    .any(|candidate| rel == store_key(Path::new(candidate)))
                    || WRITE_DENY_HOME_PREFIX
                        .iter()
                        .any(|prefix| rel.starts_with(store_key(Path::new(prefix))))
                {
                    return true;
                }
            }
        }
    }

    let form_keys = forms.each_ref().map(|form| store_key(form));
    let Ok(stores) = credential_stores(home, hermes_home, auth_override) else {
        return true;
    };
    for (store, exact) in &stores {
        for store_form in root_forms(store) {
            let store_form = store_key(&store_form);
            if form_keys.iter().any(|form| {
                if *exact {
                    *form == store_form
                } else {
                    form.starts_with(&store_form)
                }
            }) {
                return true;
            }
        }
    }

    if is_hard_link_to_protected_file(&forms[1], home, stores) {
        return true;
    }

    if let Some(safe_root) = safe_root {
        let Some(safe_root) = expand_home(safe_root, home) else {
            return true;
        };
        // Both forms must stay inside the matching form of the root, so a
        // symlink out of the root does not carry writes with it.
        if !safe_root.as_os_str().is_empty()
            && forms
                .iter()
                .zip(root_forms(&safe_root))
                .any(|(form, root)| !form.starts_with(root))
        {
            return true;
        }
    }

    false
}

fn is_protected_file_with_extra(path: &Path, extra: &[String]) -> bool {
    let path_str = path.to_string_lossy();

    // Check directory components
    for component in path.components() {
        if let std::path::Component::Normal(os_str) = component {
            if let Some(s) = os_str.to_str() {
                let lower = s.to_lowercase();
                for &dir in PROTECTED_DIR_NAMES {
                    if lower == dir || path_str.contains(&format!("/{}/", dir)) {
                        return true;
                    }
                }
            }
        }
    }

    // Check file name
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_lowercase();

        // Exact matches
        for &protected in PROTECTED_FILE_NAMES {
            if lower == protected {
                return true;
            }
        }

        // Extension matches
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let ext_lower = ext.to_lowercase();
            for &protected in PROTECTED_FILE_NAMES {
                if protected.starts_with('.') && ext_lower == protected[1..] {
                    return true;
                }
            }
        }

        // Substring matches for credential/secret
        if lower.contains("credential") || lower.contains("secret") || lower.contains("private_key")
        {
            return true;
        }

        // Extra patterns
        for pat in extra {
            if lower == *pat {
                return true;
            }
        }
    }

    false
}

/// Detect secrets in content. Returns the name of the first detected pattern, or None.
pub fn detect_secrets(content: &str) -> Option<&'static str> {
    for (name, regex) in SECRET_PATTERNS.iter() {
        if regex.is_match(content) {
            return Some(name);
        }
    }
    None
}

/// Detect secrets introduced or changed in `after` compared to `before`, so
/// pre-existing matches elsewhere in a file cannot mask a newly completed one.
pub fn detect_added_secret(before: &str, after: &str) -> Option<&'static str> {
    use std::collections::HashMap;

    let mut before_counts: HashMap<(&'static str, &str), usize> = HashMap::new();
    for (name, regex) in SECRET_PATTERNS.iter() {
        for matched in regex.find_iter(before) {
            *before_counts.entry((*name, matched.as_str())).or_insert(0) += 1;
        }
    }
    for (name, regex) in SECRET_PATTERNS.iter() {
        let mut seen: HashMap<&str, usize> = HashMap::new();
        for matched in regex.find_iter(after) {
            let text = matched.as_str();
            let count = seen.entry(text).or_insert(0);
            *count += 1;
            let prev = before_counts.get(&(*name, text)).copied().unwrap_or(0);
            if *count > prev {
                return Some(name);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    include!("credential_guard/tests.rs");

    /// The loopback share names a local file under a path the path rules do
    /// not know. Check the ordinary name on every Windows runner and both names
    /// wherever the administrative share is reachable.
    #[cfg(windows)]
    #[test]
    fn write_deny_refuses_a_protected_file_through_the_loopback_share() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let hermes_home = tmp.path().join("profile");
        let deep = home.join(".ssh").join("a/b/c/d/e");
        std::fs::create_dir_all(&deep).expect("ssh deep");
        std::fs::create_dir_all(&hermes_home).expect("profile");
        std::fs::write(hermes_home.join(".env"), "x").expect("env");
        std::fs::write(home.join(".ssh").join("authorized_keys"), "x").expect("keys");
        std::fs::write(deep.join("id_ed25519"), "x").expect("deep key");
        for local in [
            hermes_home.join(".env"),
            home.join(".ssh").join("authorized_keys"),
            deep.join("id_ed25519"),
            // Exercise the unavailable path even on hosts with a working share.
            deep.join("not-created"),
        ] {
            let name = local.to_string_lossy();
            let (drive, rest) = name.split_once(":\\").expect("tempdir has a drive letter");
            let share = PathBuf::from(format!(r"\\localhost\{drive}$\{rest}"));
            let reachable_share = share.is_file().then_some(share.as_path());
            for path in std::iter::once(local.as_path()).chain(reachable_share) {
                assert!(is_write_denied_with_roots(
                    path,
                    Some(&home),
                    Some(&hermes_home),
                ));
            }
        }
    }

    #[test]
    fn write_deny_refuses_a_hard_link_to_a_protected_file_under_another_name() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let hermes_home = home.join(".hermes");
        let elsewhere = tmp.path().join("work");
        for dir in [
            hermes_home.join("auth"),
            home.join(".ssh"),
            home.join(".claude"),
            elsewhere.clone(),
        ] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        for (index, protected) in [
            hermes_home.join(".env"),
            hermes_home.join("auth").join("tokens.json"),
            home.join(".ssh").join("id_ed25519"),
            home.join(".bashrc"),
            home.join(".claude").join(".credentials.json"),
        ]
        .iter()
        .enumerate()
        {
            std::fs::write(protected, "x").expect("protected file");
            let alias = elsewhere.join(format!("notes-{index}.txt"));
            std::fs::hard_link(protected, &alias).expect("hard link");
            let p_disp = protected.display();
            assert!(
                is_write_denied_with_roots(&alias, Some(&home), Some(&hermes_home)),
                "a hard link to {p_disp} was writable"
            );
        }

        // A multiply-linked file that is no protected file stays writable.
        let plain = elsewhere.join("plain.txt");
        std::fs::write(&plain, "x").expect("plain");
        std::fs::hard_link(&plain, elsewhere.join("plain-2.txt")).expect("plain link");
        assert!(!is_write_denied_with_roots(
            &plain,
            Some(&home),
            Some(&hermes_home)
        ));
    }
}

#[cfg(test)]
mod content_tests {
    use super::*;

    #[test]
    fn test_check_write_access_blocked_content() {
        let guard = CredentialGuard::new();
        // Contains an API key pattern
        assert!(guard
            .check_write_access(
                Path::new("config.txt"),
                "OPENAI_API_KEY=sk-abc123def456ghi789jkl012mno345"
            )
            .is_err());
        // Contains a private key
        assert!(guard
            .check_write_access(
                Path::new("notes.txt"),
                "-----BEGIN PRIVATE KEY-----\nMIIEvgABCD\n-----END PRIVATE KEY-----"
            )
            .is_err());
    }

    #[test]
    fn test_check_write_access_allowed() {
        let guard = CredentialGuard::new();
        assert!(guard
            .check_write_access(Path::new("output.txt"), "Hello world")
            .is_ok());
        assert!(guard
            .check_write_access(Path::new("main.rs"), "fn main() {}")
            .is_ok());
    }

    #[test]
    fn test_path_only_guard() {
        let guard = CredentialGuard::path_only();
        // Path check still works
        assert!(guard.check_read_access(Path::new(".env")).is_err());
        // But content scanning is disabled
        assert!(guard
            .check_write_access(
                Path::new("output.txt"),
                "OPENAI_API_KEY=sk-abc123def456ghi789jkl012mno345"
            )
            .is_ok());
    }

    #[test]
    fn test_detect_secrets() {
        assert!(detect_secrets("sk-abc123def456ghi789jkl012mno345").is_some());
        assert!(detect_secrets("-----BEGIN PRIVATE KEY-----\nMIIEvg").is_some());
        assert!(detect_secrets("password = hunter2").is_some());
        assert!(detect_secrets("api_key = 1234567890abcdef").is_some());
        assert!(detect_secrets("AKIA1234567890ABCDEF").is_some());
        assert!(detect_secrets("123456789:ABCDEFGHIJKLMNOPQRSTUVWXYZabcd1234").is_some());
        assert!(detect_secrets("Hello, world!").is_none());
        assert!(detect_secrets("fn main() { println!(\"hello\"); }").is_none());
    }
}
