//! Host directory guard for Docker working-directory binds and container reuse.
//!
//! Refuses binding a user home, any Hermes / Reformed Agent home, any ancestor
//! containing one, or profile state inside a Hermes home outside its work trees
//! at `/workspace` or `/host-cwd*`. Existing containers inspected before reuse
//! fail closed on unreadable mounts, missing full IDs, or unmappable Docker Desktop
//! WSL sources.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

const DESKTOP_DRIVE_PREFIXES: &[&str] = &["/run/desktop/mnt/host/", "/host_mnt/"];
const UNMAPPABLE_PREFIXES: &[&str] = &[
    "/mnt/wsl/docker-desktop-bind-mounts/",
    "/run/desktop/mnt/host/wsl/",
];

pub(crate) fn is_cwd_mount_target(dest: &str) -> bool {
    dest == "/workspace" || dest == "/host-cwd" || dest.starts_with("/host-cwd-")
}

#[cfg(windows)]
pub(super) fn strip_verbatim(path: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];

    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let Some(rest) = wide.strip_prefix(&VERBATIM) else {
        return path;
    };
    let is_unc = rest.len() >= 4
        && rest[..4]
            .iter()
            .zip(b"UNC\\")
            .all(|(&w, &b)| w <= 0x7f && (w as u8).eq_ignore_ascii_case(&b));
    if is_unc {
        let mut out = Vec::with_capacity(rest.len() - 2);
        out.extend_from_slice(&[b'\\' as u16, b'\\' as u16]);
        out.extend_from_slice(&rest[4..]);
        return PathBuf::from(OsString::from_wide(&out));
    }
    if rest.len() >= 2
        && rest[0] <= 0x7f
        && (rest[0] as u8).is_ascii_alphabetic()
        && rest[1] == b':' as u16
    {
        return PathBuf::from(OsString::from_wide(rest));
    }
    path
}

#[cfg(not(windows))]
pub(super) fn strip_verbatim(path: PathBuf) -> PathBuf {
    path
}

fn pop_or_push_parent(resolved: &mut PathBuf) {
    match resolved.components().next_back() {
        Some(Component::Normal(_)) => {
            resolved.pop();
        }
        Some(Component::RootDir) => {}
        None | Some(Component::Prefix(_) | Component::ParentDir | Component::CurDir) => {
            resolved.push(Component::ParentDir);
        }
    }
}

pub(crate) fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return strip_verbatim(canon);
    }
    let mut resolved = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => pop_or_push_parent(&mut resolved),
            Component::Normal(part) => {
                resolved.push(part);
                if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = strip_verbatim(canon);
                }
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    resolved
}

#[cfg(any(windows, target_os = "macos"))]
fn os_eq_case_insensitive(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    a.to_str()
        .zip(b.to_str())
        .map_or_else(|| a == b, |(l, r)| l.to_lowercase() == r.to_lowercase())
}

#[cfg(windows)]
fn prefixes_match(a: std::path::Prefix<'_>, b: std::path::Prefix<'_>) -> bool {
    use std::path::Prefix;
    match (a, b) {
        (Prefix::Disk(x) | Prefix::VerbatimDisk(x), Prefix::Disk(y) | Prefix::VerbatimDisk(y)) => {
            x.eq_ignore_ascii_case(&y)
        }
        (
            Prefix::UNC(s1, h1) | Prefix::VerbatimUNC(s1, h1),
            Prefix::UNC(s2, h2) | Prefix::VerbatimUNC(s2, h2),
        ) => os_eq_case_insensitive(s1, s2) && os_eq_case_insensitive(h1, h2),
        (Prefix::Verbatim(x), Prefix::Verbatim(y)) | (Prefix::DeviceNS(x), Prefix::DeviceNS(y)) => {
            os_eq_case_insensitive(x, y)
        }
        _ => false,
    }
}

fn components_match_protection(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        match (a, b) {
            (Component::Prefix(pa), Component::Prefix(pb)) => prefixes_match(pa.kind(), pb.kind()),
            (Component::Normal(na), Component::Normal(nb)) => os_eq_case_insensitive(na, nb),
            _ => a == b,
        }
    }
    #[cfg(target_os = "macos")]
    {
        match (a, b) {
            (Component::Normal(na), Component::Normal(nb)) => os_eq_case_insensitive(na, nb),
            _ => a == b,
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        a == b
    }
}

pub(super) fn native_suffix_under(source: &Path, base: &Path) -> Option<PathBuf> {
    let mut src = source.components();
    for base_comp in base.components() {
        let src_comp = src.next()?;
        if !components_match_protection(src_comp, base_comp) {
            return None;
        }
    }
    Some(src.collect())
}

/// Preserves native path identity for explicit volume exemptions (no host trimming,
/// no Unix backslash rewriting, no blind Windows lowercasing, and no lossy UTF-8 conversion).
pub(crate) fn host_path_key(raw: &str) -> Option<String> {
    let resolved = resolve_path(Path::new(raw));
    let key = resolved.to_str()?;
    #[cfg(windows)]
    {
        Some(key.replace('\\', "/"))
    }
    #[cfg(not(windows))]
    {
        Some(key.to_owned())
    }
}

fn collect_distinct_paths(raw: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for path in raw {
        let resolved = resolve_path(&path);
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    }
    out
}

fn profile_root_ancestor(hermes_home: &Path) -> Option<PathBuf> {
    let parent = hermes_home.parent()?;
    (parent.file_name().and_then(|n| n.to_str()) == Some("profiles"))
        .then(|| parent.parent().map(Path::to_path_buf))
        .flatten()
}

fn user_homes() -> Vec<PathBuf> {
    let mut paths = vec![hermes_config::user_home_dir()];
    if let Some(real_home) = std::env::var_os("HERMES_REAL_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        paths.push(real_home);
    }
    collect_distinct_paths(paths)
}

fn hermes_homes(users: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let active = hermes_config::hermes_home();
    let active_resolved = resolve_path(&active);
    let mut paths = vec![active.clone(), active_resolved.clone()];
    for candidate in [&active, &active_resolved] {
        if let Some(root) = profile_root_ancestor(candidate) {
            paths.push(root);
        }
    }
    for user in users {
        paths.push(user.join(".reformed-agent"));
        paths.push(user.join(".hermes"));
        paths.push(user.join(".hermes-agent-ultra"));
        let extra = hermes_config::paths::protected_agent_homes(user).map_err(|err| {
            format!(
                "protected agent homes under {} could not be enumerated ({err})",
                user.display()
            )
        })?;
        paths.extend(extra);
    }
    Ok(collect_distinct_paths(paths))
}

fn is_work_tree(rel: &Path) -> bool {
    let Some(mut parts) = rel
        .components()
        .map(|c| c.as_os_str().to_str())
        .collect::<Option<Vec<&str>>>()
    else {
        return false;
    };
    if parts.first() == Some(&"profiles") {
        if parts.len() < 2 {
            return false;
        }
        parts.drain(..2);
    }
    matches!(
        parts.as_slice(),
        ["hermes-agent", ..]
            | ["workspace", ..]
            | ["kanban", "workspaces", _, ..]
            | ["kanban", "boards", _, "workspaces", _, ..]
            | ["sandboxes", "docker", _, "workspace", ..]
    )
}

/// Why `host_dir` must not be bound read-write as the container's working directory,
/// or `None` when mounting it is permitted.
pub(crate) fn host_cwd_mount_refusal(host_dir: &Path) -> Option<String> {
    let source = resolve_path(host_dir);
    let users = user_homes();
    let hermes = match hermes_homes(&users) {
        Ok(homes) => homes,
        Err(reason) => return Some(reason),
    };
    let groups = [("a Hermes home", &hermes), ("the home directory", &users)];
    for (label, homes) in groups {
        if let Some(home) = homes
            .iter()
            .find(|h| native_suffix_under(&source, h).is_some_and(|r| r.as_os_str().is_empty()))
        {
            return Some(format!("it is {label} ({})", home.display()));
        }
    }
    for (label, homes) in groups {
        if let Some(home) = homes
            .iter()
            .find(|h| native_suffix_under(h, &source).is_some())
        {
            return Some(format!("it contains {label} ({})", home.display()));
        }
    }
    for home in &hermes {
        if let Some(rel) = native_suffix_under(&source, home) {
            if !is_work_tree(&rel) {
                return Some(format!(
                    "it is inside the Hermes home ({}) outside its work trees",
                    home.display()
                ));
            }
        }
    }
    None
}

fn is_bind_host_spec(host: &str) -> bool {
    let bytes = host.as_bytes();
    let has_win_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    has_win_drive || matches!(host, "." | ".." | "~") || host.contains('/') || host.contains('\\')
}

/// Parses `host:/container[:mode]` bind specs into `(host_path_key, trimmed_dest, writable)`.
/// Bare Docker named volumes (e.g. `home:/workspace`) are excluded.
pub(crate) fn parse_volume_spec(spec: &str) -> Option<(String, String, bool)> {
    let bytes = spec.as_bytes();
    let search_from = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        2
    } else {
        0
    };
    let sep = search_from + spec[search_from..].find(":/")?;
    let host = &spec[..sep];
    if host.is_empty() || !is_bind_host_spec(host) {
        return None;
    }
    let rest = &spec[sep + 1..];
    let (dest_raw, mode) = rest.split_once(':').unwrap_or((rest, ""));
    let dest = dest_raw.trim_end_matches('/');
    if dest.is_empty() {
        return None;
    }
    let writable = !mode
        .split(',')
        .any(|opt| opt.trim().eq_ignore_ascii_case("ro"));
    Some((host_path_key(host)?, dest.to_owned(), writable))
}

pub(crate) fn requested_volumes_map(volumes: &[String]) -> HashMap<(String, String), bool> {
    let mut requested = HashMap::new();
    for spec in volumes {
        if let Some((host_key, dest, writable)) = parse_volume_spec(spec) {
            let entry = requested.entry((host_key, dest)).or_insert(false);
            *entry |= writable;
        }
    }
    requested
}

fn is_absolute_host_source(source: &str) -> bool {
    let bytes = source.as_bytes();
    source.starts_with('/')
        || source.starts_with(r"\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

fn protection_spellings(source: &str) -> Option<Vec<String>> {
    if !is_absolute_host_source(source) || UNMAPPABLE_PREFIXES.iter().any(|p| source.starts_with(p))
    {
        return None;
    }
    let mut spellings = vec![source.to_owned()];
    for prefix in DESKTOP_DRIVE_PREFIXES {
        if let Some(after) = source.strip_prefix(prefix) {
            spellings.push(format!("/{after}"));
            let (drive, tail) = after.split_once('/').unwrap_or((after, ""));
            if drive.len() == 1 && drive.bytes().all(|b| b.is_ascii_alphabetic()) {
                spellings.push(format!("{}:/{tail}", drive.to_ascii_uppercase()));
                let wsl = if tail.is_empty() {
                    format!("/mnt/{}", drive.to_ascii_lowercase())
                } else {
                    format!("/mnt/{}/{tail}", drive.to_ascii_lowercase())
                };
                spellings.push(wsl);
            }
        }
    }
    Some(spellings)
}

fn exemption_spellings(source: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        let mut spellings = vec![source.to_owned()];
        for prefix in DESKTOP_DRIVE_PREFIXES {
            if let Some(after) = source.strip_prefix(prefix) {
                let (drive, tail) = after.split_once('/').unwrap_or((after, ""));
                if drive.len() == 1 && drive.bytes().all(|b| b.is_ascii_alphabetic()) {
                    spellings.push(format!("{}:/{tail}", drive.to_ascii_uppercase()));
                }
            }
        }
        spellings
    }
    #[cfg(not(windows))]
    {
        vec![source.to_owned()]
    }
}

fn is_explicitly_requested(
    source: &str,
    destination: &str,
    writable: bool,
    requested: &HashMap<(String, String), bool>,
) -> bool {
    exemption_spellings(source).iter().any(|s| {
        let Some(key) = host_path_key(s) else {
            return false;
        };
        match requested.get(&(key, destination.to_owned())) {
            Some(true) => true,
            Some(false) => !writable,
            None => false,
        }
    })
}

fn normalize_container_dest(raw: &str) -> &str {
    if !raw.starts_with('/') {
        return "";
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        "/"
    } else {
        trimmed
    }
}

fn check_single_mount(
    mount: &serde_json::Value,
    requested: &HashMap<(String, String), bool>,
) -> Option<String> {
    let Some(mount_type) = mount
        .get("Type")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Some("its mounts could not be read".to_owned());
    };
    if mount_type != "bind" {
        return None;
    }
    let destination = mount
        .get("Destination")
        .and_then(serde_json::Value::as_str)
        .map(normalize_container_dest)
        .unwrap_or("");
    if destination.is_empty() {
        return Some("its mounts could not be read".to_owned());
    }
    if !is_cwd_mount_target(destination) {
        return None;
    }
    let source = mount
        .get("Source")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let Some(spellings) = protection_spellings(source) else {
        return Some(format!(
            "its {destination} source {source:?} cannot be mapped to a host path"
        ));
    };
    let writable = mount.get("RW").and_then(serde_json::Value::as_bool) != Some(false);
    if is_explicitly_requested(source, destination, writable, requested) {
        return None;
    }
    for spelling in &spellings {
        if let Some(reason) = host_cwd_mount_refusal(Path::new(spelling)) {
            return Some(format!("it binds {source} at {destination}: {reason}"));
        }
    }
    None
}

fn cwd_bind_refusal_value(
    mounts_val: Option<&serde_json::Value>,
    requested: &HashMap<(String, String), bool>,
) -> Option<String> {
    let Some(mounts) = mounts_val.and_then(serde_json::Value::as_array) else {
        return Some("its mounts could not be read".to_owned());
    };
    if !mounts.iter().all(serde_json::Value::is_object) {
        return Some("its mounts could not be read".to_owned());
    }
    for mount in mounts {
        if let Some(reason) = check_single_mount(mount, requested) {
            return Some(reason);
        }
    }
    None
}

/// Why an existing container must not be reused given `{{json .Mounts}}` output `mounts_json`,
/// or `None` when all binds at `/workspace` and `/host-cwd*` pass the mount guard.
#[cfg(test)]
pub(crate) fn cwd_bind_refusal(
    mounts_json: Option<&str>,
    requested: &HashMap<(String, String), bool>,
) -> Option<String> {
    let parsed = mounts_json.and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
    cwd_bind_refusal_value(parsed.as_ref(), requested)
}

fn is_valid_full_container_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Validates a combined `{"Id":{{json .Id}},"Mounts":{{json .Mounts}}}` inspect payload.
/// Returns `Ok(full_64_hex_id)` when both the immutable container ID and all mounts pass.
pub(crate) fn inspect_reuse_result(
    inspect_json: Option<&str>,
    requested: &HashMap<(String, String), bool>,
) -> Result<String, String> {
    let parsed = inspect_json.and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
    let Some(obj) = parsed.as_ref().and_then(serde_json::Value::as_object) else {
        return Err("its mounts could not be read".to_owned());
    };
    let Some(full_id) = obj
        .get("Id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| is_valid_full_container_id(id))
    else {
        return Err("its container ID could not be read".to_owned());
    };
    if let Some(reason) = cwd_bind_refusal_value(obj.get("Mounts"), requested) {
        return Err(reason);
    }
    Ok(full_id.to_owned())
}
