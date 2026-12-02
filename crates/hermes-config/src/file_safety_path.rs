//! Path lexical normalization, Windows NT/UNC guards and bounded symlink-chain resolution.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

pub(super) const MAX_SYMLINK_HOPS: usize = 64;
pub(super) const MAX_CHAIN_PROBES: usize = 512;

/// Fold `.` and `..` out of `path` lexically without following symlinks.
pub fn normalize_path_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

pub(super) fn is_nt_namespace_or_remote_unc(raw: &str, windows: bool) -> bool {
    is_nt_namespace_path(raw) || is_remote_unc_path(raw, windows)
}

pub(super) fn nt_namespace_block_message(raw: &str) -> String {
    format!(
        "Access denied: {raw} uses a Windows NT or device namespace prefix \
         (\\??\\, \\\\.\\ or \\\\?\\ other than a drive); use a normal absolute path."
    )
}

fn is_remote_unc_path(raw: &str, windows: bool) -> bool {
    let s = raw.replace('/', "\\");
    let starts_unc = raw.starts_with(r"\\") || (windows && s.starts_with(r"\\"));
    if !starts_unc {
        return false;
    }
    !s.starts_with(r"\\?\")
        && !s.starts_with(r"\\.\")
        && s.strip_prefix(r"\\")
            .and_then(|rest| rest.split_once('\\'))
            .is_some_and(|(host, _)| !host.is_empty() && !is_local_unc_host(host, false))
}

/// Every `\\?\` form but a rooted drive (`\\?\C:\`), plus `\??\`, `\\.\`,
/// `\Device\` and `\GLOBAL??\`, reaches the NT object namespace.
fn is_nt_namespace_path(raw: &str) -> bool {
    let s = raw.replace('/', "\\").to_ascii_lowercase();
    s.starts_with(r"\??\")
        || s.starts_with(r"\\.\")
        || s.starts_with(r"\device\")
        || s.starts_with(r"\global??\")
        || s.strip_prefix(r"\\?\").is_some_and(|rest| {
            !matches!(rest.as_bytes(), [letter, b':', b'\\', ..] if letter.is_ascii_alphabetic())
        })
}

/// On Windows, a local administrative share (`\\localhost\C$\x` or
/// `\\<COMPUTERNAME>.<domain>\C$\x`) names the local `C:\x`; the name checks
/// need that spelling, whilst remote-host gating stays stricter.
pub(super) fn local_drive_spelling(raw: &str, windows: bool) -> PathBuf {
    let s = raw.replace('/', "\\");
    let share = s.strip_prefix(r"\\").and_then(|rest| rest.split_once('\\'));
    if let Some((_, share)) = share.filter(|(host, _)| windows && is_local_unc_host(host, true)) {
        let (drive, tail) = share.split_once('\\').unwrap_or((share, ""));
        if let [letter @ (b'a'..=b'z' | b'A'..=b'Z'), b'$'] = drive.as_bytes() {
            return PathBuf::from(format!("{}:\\{tail}", char::from(*letter)));
        }
    }
    PathBuf::from(raw)
}

pub(super) trait ChainFs {
    fn read_link(&mut self, path: &Path) -> std::io::Result<PathBuf>;
    fn canonicalize(&mut self, path: &Path) -> std::io::Result<PathBuf>;
}

pub(super) struct RealChainFs;

impl ChainFs for RealChainFs {
    fn read_link(&mut self, path: &Path) -> std::io::Result<PathBuf> {
        std::fs::read_link(path)
    }

    fn canonicalize(&mut self, path: &Path) -> std::io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }
}

/// Map a local UNC administrative share path (`\\localhost\C$\...`) to its
/// local drive spelling (`C:\...`) on Windows so validation and I/O open the
/// exact same path, or return `path` unchanged when `windows` is false.
pub fn canonical_local_io_path_for(path: &Path, windows: bool) -> PathBuf {
    local_drive_spelling(&path.to_string_lossy(), windows)
}

/// Map a local UNC administrative share path (`\\localhost\C$\...`) to its
/// local drive spelling (`C:\...`) on Windows so validation and I/O open the
/// exact same path. Other paths are returned unchanged.
pub fn canonical_local_io_path(path: &Path) -> PathBuf {
    canonical_local_io_path_for(path, cfg!(windows))
}

pub(super) fn abs_for(path: &Path, windows: bool) -> PathBuf {
    let raw = path.to_string_lossy();
    let rooted = matches!(
        raw.as_bytes(),
        [letter, b':', b'\\' | b'/', ..] if letter.is_ascii_alphabetic()
    ) || raw.starts_with(r"\\")
        || raw.starts_with("//");
    if windows && rooted {
        return path.to_path_buf();
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn env_lower(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|val| val.trim().to_ascii_lowercase())
        .filter(|val| !val.is_empty())
}

fn is_local_unc_host(raw_host: &str, allow_unmatched_subdomain: bool) -> bool {
    let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if matches!(
        host.as_str(),
        "localhost" | "[::1]" | "0--1.ipv6-literal.net"
    ) || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    {
        return true;
    }
    let Some(comp) = env_lower("COMPUTERNAME").filter(|name| !name.contains('.')) else {
        return false;
    };
    if (!raw_host.contains('.') && host == comp)
        || (allow_unmatched_subdomain && host.split('.').next() == Some(comp.as_str()))
    {
        return true;
    }
    env_lower("USERDNSDOMAIN")
        .map(|domain| domain.trim_matches('.').to_string())
        .filter(|domain| !domain.is_empty())
        .is_some_and(|domain| host == format!("{comp}.{domain}"))
}

pub(super) fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

pub(super) struct ChainBudget {
    pub hops_left: usize,
    pub probes_left: usize,
    pub link_cache: HashMap<PathBuf, Option<PathBuf>>,
    canonical_cache: HashMap<PathBuf, Option<PathBuf>>,
}

impl ChainBudget {
    pub(super) fn new(hops_left: usize, probes_left: usize) -> Self {
        Self {
            hops_left,
            probes_left,
            link_cache: HashMap::new(),
            canonical_cache: HashMap::new(),
        }
    }

    pub(super) fn take_probe(&mut self) -> bool {
        if self.probes_left == 0 {
            return false;
        }
        self.probes_left -= 1;
        true
    }
}

/// Follow up to [`MAX_SYMLINK_HOPS`] symlinks (including dangling links and
/// symlinked directory components), returning every intermediate and final
/// resolved path so guards never skip an intermediate hop such as `/dev/stdin`.
pub fn resolve_path_chain(path: &Path) -> Vec<PathBuf> {
    resolve_path_chain_for(path, cfg!(windows)).0
}

pub(super) fn resolve_path_chain_budgeted_with(
    path: &Path,
    windows: bool,
    budget: &mut ChainBudget,
    fs: &mut dyn ChainFs,
) -> (Vec<PathBuf>, bool) {
    if is_nt_namespace_or_remote_unc(&path.to_string_lossy(), windows) {
        return (vec![path.to_path_buf()], false);
    }
    let abs = abs_for(path, windows);
    resolve_chain_budgeted_with(abs, windows, budget, fs)
}

pub(super) fn resolve_path_chain_for(path: &Path, windows: bool) -> (Vec<PathBuf>, bool) {
    let mut budget = ChainBudget::new(MAX_SYMLINK_HOPS, MAX_CHAIN_PROBES);
    resolve_path_chain_budgeted_with(path, windows, &mut budget, &mut RealChainFs)
}

struct ChainWalk<'a> {
    windows: bool,
    budget: &'a mut ChainBudget,
    visited: Vec<PathBuf>,
    seen: HashSet<(PathBuf, Vec<std::ffi::OsString>)>,
    fs: &'a mut dyn ChainFs,
}

impl ChainWalk<'_> {
    fn step_symlink(
        &mut self,
        resolved: &Path,
        target: PathBuf,
        tail: &[Component<'_>],
    ) -> Result<PathBuf, bool> {
        if !matches!(
            tail.iter().find(|c| !matches!(c, Component::CurDir)),
            Some(Component::ParentDir)
        ) {
            push_unique(&mut self.visited, resolved.to_path_buf());
        }
        let untrusted = is_nt_namespace_or_remote_unc(&target.to_string_lossy(), self.windows);
        let next = if untrusted {
            target
        } else {
            let mut joined = resolved
                .parent()
                .expect("pushed segment has a parent")
                .join(target);
            for rem in tail {
                joined.push(rem.as_os_str());
            }
            joined
        };
        if self.budget.hops_left == 0 {
            if untrusted {
                push_unique(&mut self.visited, next);
            }
            return Err(true);
        }
        let key = (
            resolved.to_path_buf(),
            tail.iter().map(|c| c.as_os_str().to_os_string()).collect(),
        );
        if !self.seen.insert(key) {
            return Err(false);
        }
        self.budget.hops_left -= 1;
        Ok(next)
    }

    fn walk_once(&mut self, current: &Path) -> Result<PathBuf, bool> {
        let components: Vec<Component<'_>> = current.components().collect();
        let mut resolved = PathBuf::new();
        for (idx, component) in components.iter().enumerate() {
            match component {
                Component::Prefix(_) | Component::RootDir => resolved.push(component.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    let _ = resolved.pop();
                }
                Component::Normal(seg) => {
                    resolved.push(seg);
                    if let Some(target) = self.lookup_link(&resolved)? {
                        return self.step_symlink(&resolved, target, &components[idx + 1..]);
                    }
                    if let Some(real) = self.lookup_canonical(&resolved)? {
                        resolved = real;
                        if is_nt_namespace_or_remote_unc(&resolved.to_string_lossy(), self.windows)
                        {
                            push_unique(&mut self.visited, resolved);
                            return Err(false);
                        }
                    }
                }
            }
        }
        push_unique(&mut self.visited, resolved);
        Err(false)
    }

    fn lookup_link(&mut self, resolved: &Path) -> Result<Option<PathBuf>, bool> {
        if let Some(cached) = self.budget.link_cache.get(resolved) {
            return Ok(cached.clone());
        }
        if !self.budget.take_probe() {
            return Err(true);
        }
        let target = self.fs.read_link(resolved).ok();
        self.budget
            .link_cache
            .insert(resolved.to_path_buf(), target.clone());
        Ok(target)
    }

    fn lookup_canonical(&mut self, resolved: &Path) -> Result<Option<PathBuf>, bool> {
        if let Some(cached) = self.budget.canonical_cache.get(resolved) {
            return Ok(cached.clone());
        }
        if !self.budget.take_probe() {
            return Err(true);
        }
        let real = self.fs.canonicalize(resolved).ok();
        self.budget
            .canonical_cache
            .insert(resolved.to_path_buf(), real.clone());
        Ok(real)
    }
}

#[cfg(test)]
pub(super) fn resolve_chain_from(current: PathBuf, windows: bool) -> (Vec<PathBuf>, bool) {
    let mut budget = ChainBudget::new(MAX_SYMLINK_HOPS, MAX_CHAIN_PROBES);
    resolve_chain_budgeted_with(current, windows, &mut budget, &mut RealChainFs)
}

#[cfg(test)]
pub(super) fn resolve_chain_with(
    current: PathBuf,
    windows: bool,
    read_link: &mut dyn FnMut(&Path) -> std::io::Result<PathBuf>,
    canonicalize: &mut dyn FnMut(&Path) -> std::io::Result<PathBuf>,
) -> (Vec<PathBuf>, bool) {
    let mut budget = ChainBudget::new(MAX_SYMLINK_HOPS, MAX_CHAIN_PROBES);
    resolve_chain_with_budget(current, windows, &mut budget, read_link, canonicalize)
}

#[cfg(test)]
pub(super) fn resolve_chain_with_budget(
    current: PathBuf,
    windows: bool,
    budget: &mut ChainBudget,
    read_link: &mut dyn FnMut(&Path) -> std::io::Result<PathBuf>,
    canonicalize: &mut dyn FnMut(&Path) -> std::io::Result<PathBuf>,
) -> (Vec<PathBuf>, bool) {
    struct CallbackChainFs<'a> {
        read_link: &'a mut dyn FnMut(&Path) -> std::io::Result<PathBuf>,
        canonicalize: &'a mut dyn FnMut(&Path) -> std::io::Result<PathBuf>,
    }
    impl ChainFs for CallbackChainFs<'_> {
        fn read_link(&mut self, path: &Path) -> std::io::Result<PathBuf> {
            (self.read_link)(path)
        }
        fn canonicalize(&mut self, path: &Path) -> std::io::Result<PathBuf> {
            (self.canonicalize)(path)
        }
    }
    let mut fs = CallbackChainFs {
        read_link,
        canonicalize,
    };
    resolve_chain_budgeted_with(current, windows, budget, &mut fs)
}

pub(super) fn resolve_chain_budgeted_with(
    mut current: PathBuf,
    windows: bool,
    budget: &mut ChainBudget,
    fs: &mut dyn ChainFs,
) -> (Vec<PathBuf>, bool) {
    let mut walk = ChainWalk {
        windows,
        budget,
        visited: Vec::new(),
        seen: HashSet::new(),
        fs,
    };
    loop {
        // Stop before calling `read_link` or `canonicalize` on an NT-namespace
        // or remote UNC target so SMB/NTLM or device handles are never opened.
        if is_nt_namespace_or_remote_unc(&current.to_string_lossy(), walk.windows) {
            push_unique(&mut walk.visited, current);
            return (walk.visited, false);
        }
        match walk.walk_once(&current) {
            Ok(next) => current = next,
            Err(hit_hop_limit) => {
                if walk.visited.is_empty() {
                    walk.visited.push(current);
                }
                return (walk.visited, hit_hop_limit);
            }
        }
    }
}

#[cfg(all(test, unix))]
pub(super) fn resolve_for(path: &Path, windows: bool) -> PathBuf {
    resolve_path_chain_for(path, windows)
        .0
        .pop()
        .expect("resolve_path_chain_for returns at least one path")
}
