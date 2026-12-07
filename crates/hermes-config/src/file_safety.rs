//! Read guard for local files the agent sends to a provider: a port of upstream
//! Hermes's `get_read_block_error` (`agent/file_safety.py`), which its
//! `raise_if_read_blocked` wraps. It checks paths only, so it is defence in depth:
//! the terminal tool can still read these files.

use std::path::{Path, PathBuf};

#[path = "file_safety_path.rs"]
mod path_guard;
#[path = "file_safety_profiles.rs"]
mod profiles;

#[cfg(all(test, unix))]
use path_guard::resolve_for;
#[cfg(all(test, windows))]
use path_guard::resolve_path_chain_for;
pub use path_guard::{
    canonical_local_io_path, canonical_local_io_path_for, normalize_path_lexical,
    resolve_path_chain,
};
use path_guard::{
    is_nt_namespace_or_remote_unc, local_drive_spelling, nt_namespace_block_message,
    resolve_path_chain_budgeted_with, ChainBudget, RealChainFs, MAX_CHAIN_PROBES, MAX_SYMLINK_HOPS,
};
#[cfg(test)]
use path_guard::{resolve_chain_from, resolve_chain_with, resolve_chain_with_budget};
#[cfg(test)]
use profiles::RealInstallFs;
use profiles::{
    install_homes_with, resolve_checked_chain, RealInstallFs as DefaultInstallFs, MAX_GUARD_HOPS,
    MAX_GUARD_PROBES,
};
#[cfg(test)]
use profiles::{InstallFs, ProfileDirEntry, ProfileEntryKind, MAX_PROFILE_ENTRIES};

/// Project env files, refused anywhere on disk; `.env.example` stays readable.
const PROJECT_ENV_NAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.development",
    ".env.production",
    ".env.test",
    ".env.staging",
    ".envrc",
];

/// Credential files under each Hermes home (the root's and every profile's). From `mcp_auth.json` on they are
/// this fork's: MCP server tokens, the skills hub token, paired devices' shared
/// secrets and the memory providers' API keys.
const CREDENTIAL_FILES: &[&str] = &[
    "auth.json",
    "auth.json.corrupt",
    "auth.lock",
    ".anthropic_oauth.json",
    ".env",
    ".op.env",
    "webhook_subscriptions.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "cache/bws_cache.json",
    "cache/bws_cache.enc.json",
    "cache/op_cache.json",
    "runtime/photon-sidecar.json",
    "mcp_auth.json",
    "hub_token",
    "pairing.json",
    "honcho.json",
    "mem0.json",
    "supermemory.json",
    "openviking.json",
    "contextlattice.json",
    "hindsight/config.json",
];

/// Credential trees under the Hermes home. `auth` holds upstream's
/// `auth/google_oauth.json` and this fork's `auth/tokens.json`; `weixin/accounts`
/// holds this fork's WeChat bot tokens.
const CREDENTIAL_DIRS: &[&str] = &[
    "auth",
    "mcp-tokens",
    "browser-profile",
    "vault",
    "webapp",
    "pairing",
    "platforms/pairing",
    "whatsapp/session",
    "platforms/whatsapp/session",
    "matrix/store",
    "platforms/matrix/store",
    "backend_migration",
    "weixin/accounts",
];

pub(crate) fn contains_profile_data(
    root: &Path,
    budget: &mut ReadChainBudget,
) -> std::io::Result<bool> {
    let entries = match std::fs::read_dir(budget.local_profile_path(root)?) {
        Ok(entries) => entries,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false)
        }
        Err(e) => return Err(e),
    };
    for entry in entries {
        budget.visit_profile_entry()?;
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        for marker in ["profiles", "cli-config.yaml", "gateway.json", "state.db"]
            .iter()
            .chain(CREDENTIAL_FILES)
            .chain(CREDENTIAL_DIRS)
        {
            if name.eq_ignore_ascii_case(marker) {
                return Ok(true);
            }
            let Some((first, rest)) = marker.split_once('/') else {
                continue;
            };
            if name.eq_ignore_ascii_case(first)
                && budget
                    .local_profile_path(&root.join(name.as_ref()).join(rest))?
                    .try_exists()?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Device and descriptor files whose reads never end, block or make no sense.
const DEVICE_PATHS: &[&str] = &[
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
    "/dev/full",
    "/dev/stdin",
    "/dev/tty",
    "/dev/console",
    "/dev/stdout",
    "/dev/stderr",
    "/dev/fd/0",
    "/dev/fd/1",
    "/dev/fd/2",
];

/// `/proc/<pid>/...` files that leak the environment, argv, memory layout or memory.
const PROC_SUFFIXES: &[&str] = &[
    "/fd/0",
    "/fd/1",
    "/fd/2",
    "/environ",
    "/cmdline",
    "/maps",
    "/smaps",
    "/smaps_rollup",
    "/numa_maps",
    "/mem",
    "/auxv",
    "/pagemap",
];

/// Shared traversal budget for checking multiple paths within a single operation
/// (such as bounding aggregate symlink work across a directory listing).
pub struct ReadChainBudget(ChainBudget);

impl Default for ReadChainBudget {
    fn default() -> Self {
        Self::new(MAX_GUARD_HOPS, MAX_GUARD_PROBES)
    }
}

impl ReadChainBudget {
    /// Charge one directory entry, including a name that does not match a profile.
    pub fn visit_profile_entry(&mut self) -> std::io::Result<()> {
        if self.0.take_probe() {
            return Ok(());
        }
        Err(std::io::Error::other(
            "profile inventory entry budget exceeded",
        ))
    }

    pub fn new(hops_left: usize, probes_left: usize) -> Self {
        Self(ChainBudget::new(hops_left, probes_left))
    }

    /// Resolve a profile path locally before inspecting its metadata.
    pub fn local_profile_path(&mut self, path: &Path) -> std::io::Result<PathBuf> {
        resolve_checked_chain(
            path,
            cfg!(windows),
            &mut self.0,
            &mut DefaultInstallFs,
            "profile path",
        )
        .map_err(std::io::Error::other)
    }
}

/// Precomputed read-safety policy for one Hermes installation.
///
/// Building this once before listing a directory avoids re-scanning
/// `profiles/` and re-resolving credential bases for every entry.
pub struct ReadSafetyGuard {
    windows: bool,
    fold_case: bool,
    hub_bases: Vec<String>,
    credential_bases: Vec<String>,
    incomplete_profiles_error: Option<String>,
}

impl Default for ReadSafetyGuard {
    fn default() -> Self {
        Self::for_installations(
            &crate::paths::hermes_home(),
            crate::paths::protected_agent_homes(&crate::paths::user_home_dir()),
            cfg!(windows),
            cfg!(any(windows, target_os = "macos")),
            &mut DefaultInstallFs,
        )
    }
}

impl ReadSafetyGuard {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn for_home(hermes_home: &Path, windows: bool, fold_case: bool) -> Self {
        Self::for_home_with(hermes_home, windows, fold_case, &mut DefaultInstallFs)
    }

    fn resolve_protected_bases(
        homes: &[PathBuf],
        active: &Path,
        windows: bool,
        fold_case: bool,
        budget: &mut ChainBudget,
        fs: &mut dyn profiles::InstallFs,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let mut resolve_key = |path: &Path| {
            resolve_checked_chain(path, windows, budget, fs, "protected base")
                .map(|resolved| deny_key(&resolved, windows, fold_case))
        };
        let hub_bases = vec![resolve_key(&home_path(active, "skills/.hub"))?];
        let mut credential_bases =
            Vec::with_capacity(homes.len() * (CREDENTIAL_DIRS.len() + CREDENTIAL_FILES.len()));
        for home in homes {
            for name in CREDENTIAL_DIRS.iter().chain(CREDENTIAL_FILES.iter()) {
                credential_bases.push(resolve_key(&home_path(home, name))?);
            }
        }
        Ok((hub_bases, credential_bases))
    }

    #[cfg(test)]
    fn for_home_with(
        hermes_home: &Path,
        windows: bool,
        fold_case: bool,
        fs: &mut dyn profiles::InstallFs,
    ) -> Self {
        Self::for_installations(hermes_home, Ok(Vec::new()), windows, fold_case, fs)
    }

    fn for_installations(
        active: &Path,
        previous: std::io::Result<Vec<PathBuf>>,
        windows: bool,
        fold_case: bool,
        fs: &mut dyn profiles::InstallFs,
    ) -> Self {
        let mut budget = ChainBudget::new(MAX_GUARD_HOPS, MAX_GUARD_PROBES);
        let mut guard = Self {
            windows,
            fold_case,
            hub_bases: Vec::new(),
            credential_bases: Vec::new(),
            incomplete_profiles_error: None,
        };
        let previous = match previous {
            Ok(homes) => homes,
            Err(error) => {
                guard.incomplete_profiles_error =
                    Some(format!("Cannot enumerate protected profiles: {error}"));
                return guard;
            }
        };
        for home in std::iter::once(active.to_path_buf())
            .chain(previous.into_iter().filter(|p| p != active))
        {
            let raw = home.to_string_lossy();
            let normalized_home = if is_nt_namespace_or_remote_unc(&raw, windows) {
                home
            } else {
                local_drive_spelling(&raw, windows)
            };
            let (homes, error) =
                install_homes_with(&normalized_home, windows, fold_case, &mut budget, fs);
            if error.is_some() {
                guard.incomplete_profiles_error = error;
                break;
            }
            match Self::resolve_protected_bases(
                &homes,
                &homes[0],
                windows,
                fold_case,
                &mut budget,
                fs,
            ) {
                Ok((hubs, creds)) => {
                    guard.hub_bases.extend(hubs);
                    guard.credential_bases.extend(creds);
                }
                Err(err) => {
                    guard.incomplete_profiles_error = Some(err);
                    break;
                }
            }
        }
        guard
    }

    /// Validate `path` using a shared traversal `budget` bounded per-path to
    /// `MAX_SYMLINK_HOPS`/`MAX_CHAIN_PROBES`. Returns `(block_error, resolved_chain, shared_exhausted)`.
    pub fn check_read_chain_with_budget(
        &self,
        path: &Path,
        budget: &mut ReadChainBudget,
    ) -> (Option<String>, Vec<PathBuf>, bool) {
        let raw = path.to_string_lossy();
        // The raw string, before any file system call: resolving `\\?\UNC\host\...`
        // or `\\host\share\...` already sends the user's credentials to that host.
        if is_nt_namespace_or_remote_unc(&raw, self.windows) {
            return (
                Some(nt_namespace_block_message(&raw)),
                vec![path.to_path_buf()],
                false,
            );
        }
        let local = local_drive_spelling(&raw, self.windows);
        let orig_hops = budget.0.hops_left;
        let orig_probes = budget.0.probes_left;
        let hop_cap = orig_hops.min(MAX_SYMLINK_HOPS);
        let probe_cap = orig_probes.min(MAX_CHAIN_PROBES);
        budget.0.hops_left = hop_cap;
        budget.0.probes_left = probe_cap;
        let (candidates, hit_limit) =
            resolve_path_chain_budgeted_with(&local, self.windows, &mut budget.0, &mut RealChainFs);
        budget.0.hops_left = orig_hops - (hop_cap - budget.0.hops_left);
        budget.0.probes_left = orig_probes - (probe_cap - budget.0.probes_left);
        let shared_exhausted = hit_limit && (budget.0.hops_left == 0 || budget.0.probes_left == 0);
        let error = self.classify_read_block(&raw, &local, &candidates, hit_limit);
        (error, candidates, shared_exhausted)
    }

    /// Validate `path` in one bounded `O(N)` resolution walk, returning
    /// `(block_error, resolved_chain)` so callers can check additional patterns
    /// across every hop without re-walking symlinks.
    pub fn check_read_chain(&self, path: &Path) -> (Option<String>, Vec<PathBuf>) {
        let mut budget = ReadChainBudget::new(MAX_SYMLINK_HOPS, MAX_CHAIN_PROBES);
        let (error, candidates, _) = self.check_read_chain_with_budget(path, &mut budget);
        (error, candidates)
    }

    pub fn read_block_error(&self, path: &Path) -> Option<String> {
        self.check_read_chain(path).0
    }

    fn classify_read_block(
        &self,
        raw: &str,
        local: &Path,
        candidates: &[PathBuf],
        hit_hop_limit: bool,
    ) -> Option<String> {
        let matches_bases = |bases: &[String]| {
            candidates.iter().any(|candidate| {
                matches_any_base(
                    &deny_key(candidate, self.windows, self.fold_case),
                    bases,
                    self.windows,
                )
            })
        };
        let reason = if is_device_path(&normalize_path_lexical(local))
            || candidates.iter().any(|candidate| is_device_path(candidate))
        {
            "is a device or process file: reading it can hang or leak process state."
        } else if matches_bases(&self.hub_bases) {
            "is an internal skills hub cache file; use skills_list or skill_view instead."
        } else if matches_bases(&self.credential_bases) {
            "is a Hermes credential store and cannot be read directly."
        } else if candidates.iter().any(|candidate| {
            is_nt_namespace_or_remote_unc(&candidate.to_string_lossy(), self.windows)
        }) {
            return Some(nt_namespace_block_message(raw));
        } else if hit_hop_limit {
            "exceeds the symlink resolution limit."
        } else if let Some(err) = &self.incomplete_profiles_error {
            return Some(err.clone());
        } else if candidates
            .iter()
            .any(|candidate| !candidate.is_dir() && is_project_env_name(candidate))
        {
            "is a secret-bearing environment file; read .env.example instead."
        } else {
            return None;
        };
        Some(format!("Access denied: {raw} {reason}"))
    }

    /// Fast read-safety check for a single pre-resolved directory entry (such
    /// as a non-symlink entry inside a directory whose canonical path is known).
    pub fn is_resolved_entry_blocked(&self, resolved_entry: &Path, is_dir: bool) -> bool {
        if self.incomplete_profiles_error.is_some() || is_device_path(resolved_entry) {
            return true;
        }
        let target = deny_key(resolved_entry, self.windows, self.fold_case);
        matches_any_base(&target, &self.hub_bases, self.windows)
            || matches_any_base(&target, &self.credential_bases, self.windows)
            || (!is_dir && is_project_env_name(resolved_entry))
            || is_nt_namespace_or_remote_unc(&resolved_entry.to_string_lossy(), self.windows)
    }
}

/// `Some("Access denied: ...")` when reading `path` could hang or expose a process
/// file, a Hermes credential store, the skills hub cache or a project `.env` file.
pub fn read_block_error(path: &Path) -> Option<String> {
    ReadSafetyGuard::new().read_block_error(path)
}

/// `fold_case`: the default file system ignores case (Windows and macOS), so
/// `~/.SSH` opens `~/.ssh` and credential names must match without it.
#[cfg(test)]
fn read_block_error_in(
    path: &Path,
    hermes_home: &Path,
    windows: bool,
    fold_case: bool,
) -> Option<String> {
    ReadSafetyGuard::for_home(hermes_home, windows, fold_case).read_block_error(path)
}

fn matches_any_base(target: &str, bases: &[String], windows: bool) -> bool {
    let sep = if windows { '\\' } else { '/' };
    bases.iter().any(|base| {
        target == base
            || target
                .strip_prefix(base.as_str())
                .is_some_and(|rest| rest.starts_with(sep))
    })
}

fn is_project_env_name(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| PROJECT_ENV_NAMES.contains(&fold(&name.to_string_lossy()).as_str()))
}

fn is_device_path(path: &Path) -> bool {
    let path = path.to_string_lossy().replace('\\', "/");
    DEVICE_PATHS.contains(&path.as_str())
        || (path.starts_with("/proc/") && PROC_SUFFIXES.iter().any(|s| path.ends_with(s)))
}

fn home_path(home: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .fold(home.to_path_buf(), |path, part| path.join(part))
}

/// A path as compared for a deny: without the `\\?\` or `\\?\UNC\` that Windows'
/// canonical form adds, mapped from loopback admin shares to their drive spelling
/// on Windows, using backslashes on Windows, and folded for case where the file
/// system ignores it.
fn deny_key(path: &Path, windows: bool, fold_case: bool) -> String {
    let raw = path.to_string_lossy();
    let normalized = if windows {
        std::borrow::Cow::Owned(raw.replace('/', "\\"))
    } else {
        raw
    };
    let unprefixed = match normalized.strip_prefix(r"\\?\") {
        Some(rest) if matches!(rest.as_bytes(), [letter, b':', b'\\', ..] if letter.is_ascii_alphabetic()) => {
            std::borrow::Cow::Borrowed(rest)
        }
        Some(rest)
            if rest
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case(r"UNC\")) =>
        {
            std::borrow::Cow::Owned(format!(r"\\{}", &rest[4..]))
        }
        _ => std::borrow::Cow::Borrowed(normalized.as_ref()),
    };
    let local = local_drive_spelling(&unprefixed, windows);
    let text = local.to_string_lossy();
    if fold_case {
        fold(&text)
    } else {
        text.into_owned()
    }
}

/// Upper then lower case, which folds `ß`, `ſ` and the `ﬆ` ligature as Python's
/// `casefold` does.
fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()
}

#[cfg(test)]
#[path = "file_safety_tests.rs"]
mod tests;
