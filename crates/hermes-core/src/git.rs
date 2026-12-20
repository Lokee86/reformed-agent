//! Git commands for reading a repository whose own configuration may be
//! hostile: nothing in it can make git run a program or fetch.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::subprocess::CommandNoWindowExt;

/// How `workspace_git` keeps git from fetching an object the repository lacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LazyFetchGuard {
    /// Git 2.45 and later take `--no-lazy-fetch`.
    Flag,
    /// Git 2.39.1 to 2.44 have no such option, and fetch only from a promisor
    /// remote, so the snapshot is kept for a repository whose config names none.
    NoPromisorRemote,
    /// A git without the option that a probe shows refuses to fetch when
    /// `GIT_NO_LAZY_FETCH` is set: the maintenance releases that added it and
    /// distribution builds that backport it under an older version string
    /// (Ubuntu 24.04's 2.43.0). A partial clone keeps its snapshot.
    NoLazyFetchEnv,
}

/// The guard the installed git supports, or `None` for a git that cannot
/// produce the snapshot safely.
pub fn lazy_fetch_guard() -> Option<LazyFetchGuard> {
    probe_lazy_fetch_guard(std::ffi::OsStr::new("git"))
}

/// [`lazy_fetch_guard`] for the git program `git`. Each probe has the
/// snapshot's time limit, so a git that never answers gives no guard.
fn probe_lazy_fetch_guard(git: &std::ffi::OsStr) -> Option<LazyFetchGuard> {
    // `git version` reads no repository.
    let version = |option: Option<&str>| {
        output_within_timeout(
            Command::new(git)
                .args(option)
                .arg("version")
                .stdin(std::process::Stdio::null())
                .suppress_windows_console(),
            GIT_SNAPSHOT_TIMEOUT,
        )
        .filter(|output| output.status.success())
    };
    if version(Some("--no-lazy-fetch")).is_some() {
        return Some(LazyFetchGuard::Flag);
    }
    let printed = String::from_utf8_lossy(&version(None)?.stdout).into_owned();
    if !is_git_2_39_1_or_later(&printed) {
        return None;
    }
    // Measured once per process for each git and version it reports.
    static PROBED: std::sync::Mutex<BTreeMap<(std::ffi::OsString, String), bool>> =
        std::sync::Mutex::new(BTreeMap::new());
    let honoured = *PROBED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry((git.to_owned(), printed))
        .or_insert_with(|| {
            honours_no_lazy_fetch_env(git, &std::env::temp_dir(), GIT_SNAPSHOT_TIMEOUT)
        });
    Some(if honoured {
        LazyFetchGuard::NoLazyFetchEnv
    } else {
        LazyFetchGuard::NoPromisorRemote
    })
}

/// Whether `git` honours `GIT_NO_LAZY_FETCH`, measured in a new directory
/// under `tmp`: a one-file repository is cloned with `--filter=blob:none` and
/// its missing blob read with the variable set. A git that honours it fails
/// the read and the blob stays missing. Any other outcome, including a
/// directory that cannot be made or a git command that runs past `timeout`,
/// reads as not honoured.
fn honours_no_lazy_fetch_env(git: &std::ffi::OsStr, tmp: &Path, timeout: Duration) -> bool {
    let Ok(dir) = tempfile::Builder::new()
        .prefix("hermes-lazy-fetch-")
        .tempdir_in(tmp)
    else {
        return false;
    };
    let run = |repo: &str, args: &[&str]| {
        output_within_timeout(
            Command::new(git)
                .arg("-C")
                .arg(dir.path().join(repo))
                .args(args)
                .env("GIT_NO_LAZY_FETCH", "1")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", dir.path().join("no-config"))
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(Stdio::null())
                .suppress_windows_console(),
            timeout,
        )
    };
    let ok = |repo: &str, args: &[&str]| run(repo, args).filter(|output| output.status.success());
    let measured = || {
        ok("", &["init", "-q", "src"])?;
        std::fs::write(dir.path().join("src/f"), "probe\n").ok()?;
        ok("src", &["add", "f"])?;
        ok(
            "src",
            &[
                "-c",
                "user.name=hermes",
                "-c",
                "user.email=hermes@localhost",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "probe",
            ],
        )?;
        ok("src", &["config", "uploadpack.allowFilter", "true"])?;
        let blob = ok("src", &["rev-parse", "HEAD:f"])?;
        let sha = String::from_utf8_lossy(&blob.stdout).trim().to_owned();
        // `--no-local` sends even a path through upload-pack, which applies the filter.
        ok(
            "",
            &[
                "-c",
                "protocol.file.allow=always",
                "clone",
                "-q",
                "--bare",
                "--no-local",
                "--filter=blob:none",
                "src",
                "dst",
            ],
        )?;
        let read = run("dst", &["cat-file", "-p", &sha])?;
        let listed = ok(
            "dst",
            &["rev-list", "--objects", "--missing=print", "--all"],
        )?;
        let missing = format!("?{sha}");
        Some(
            !read.status.success()
                && String::from_utf8_lossy(&listed.stdout)
                    .split_whitespace()
                    .any(|entry| entry == missing),
        )
    };
    measured().unwrap_or(false)
}

/// Whether `git version` printed 2.39.1 or a later version. An older git gets
/// no snapshot. `git status` reads the workspace's `.gitattributes`, and a
/// hostile one can overflow the attribute parser before 2.39.1
/// (CVE-2022-23521). Before 2.31 git also ignores the indexed `GIT_CONFIG_*`
/// variables that carry the filter overrides. A distribution's patched build
/// of an older version is refused too, as its number does not show the patch.
pub fn is_git_2_39_1_or_later(version: &str) -> bool {
    let mut numbers = version
        .trim()
        .strip_prefix("git version ")
        .unwrap_or_default()
        .split(|c: char| c == '.' || c.is_whitespace())
        .map(|number| number.parse::<u32>().ok());
    let (Some(Some(major)), Some(Some(minor)), Some(Some(patch))) =
        (numbers.next(), numbers.next(), numbers.next())
    else {
        return false;
    };
    (major, minor, patch) >= (2, 39, 1)
}

/// A `git` command for reading the workspace that the workspace's own
/// `.git/config` cannot use to run a program: an empty `core.fsmonitor`
/// disables the fsmonitor program on every git version, `log.showSignature`
/// off stops `git log` running `gpg.program`, and `--no-optional-locks` keeps
/// `git status` from writing the index, so no index hook runs. Disable every
/// configured filter too: status can run clean/process commands while hashing
/// tracked files. Reading config names itself does not execute those commands.
/// Git must not fetch an object the repository lacks from a promisor remote
/// either, which runs `core.sshCommand` or a remote helper: `guard` says how.
/// A repository whose own config names a user (see [`names_a_user`]) gets
/// no command. A filter or diff program that only a submodule's own config
/// names is out of reach of these overrides, so [`ReadOnlyGit::command`] keeps
/// git out of submodule worktrees.
pub fn workspace_git(root: &Path, guard: LazyFetchGuard) -> Option<ReadOnlyGit> {
    workspace_git_with(std::ffi::OsStr::new("git"), root, guard).map(ReadOnlyGit)
}

/// A git command from [`workspace_git`] or [`read_only_git`] that has no
/// subcommand yet. [`ReadOnlyGit::command`] names one.
#[must_use]
#[derive(Debug)]
pub struct ReadOnlyGit(Command);

/// The git subcommands a [`ReadOnlyGit`] runs. `Branch` and `Config` take any
/// arguments, so the caller keeps them to reads (`--show-current`, `--get`):
/// `branch -D` or `config <key> <value>` would write, and `config --edit` or
/// `branch --edit-description` would start `core.editor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitRead {
    Status,
    Diff,
    Log,
    RevParse,
    LsFiles,
    Branch,
    Config,
}

impl GitRead {
    /// Every subcommand, for tests that cover each one.
    pub const ALL: [GitRead; 7] = [
        GitRead::Status,
        GitRead::Diff,
        GitRead::Log,
        GitRead::RevParse,
        GitRead::LsFiles,
        GitRead::Branch,
        GitRead::Config,
    ];

    pub fn name(self) -> &'static str {
        match self {
            GitRead::Status => "status",
            GitRead::Diff => "diff",
            GitRead::Log => "log",
            GitRead::RevParse => "rev-parse",
            GitRead::LsFiles => "ls-files",
            GitRead::Branch => "branch",
            GitRead::Config => "config",
        }
    }

    /// The options that follow the subcommand. A submodule's own config can
    /// name a filter or a diff program that the overrides do not reach, and
    /// status and diff run status inside a submodule's worktree to
    /// find changes there, unless `--ignore-submodules` says otherwise. Only
    /// the command line outranks a repository's `submodule.<name>.ignore`, so
    /// `diff.ignoreSubmodules` in config is not enough. `dirty` still reports
    /// a changed gitlink without reading the submodule's config. Status and
    /// diff never run textconv or an external diff driver; log does neither
    /// without `-p`, and these keep it so with one.
    fn guards(self) -> &'static [&'static str] {
        match self {
            GitRead::Status => &["--ignore-submodules=dirty"],
            GitRead::Diff | GitRead::Log => &[
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=dirty",
            ],
            // None of these read a worktree file through a filter or enter a
            // submodule: `ls-files` recurses only with `--recurse-submodules`,
            // and ignores `submodule.recurse`.
            GitRead::RevParse | GitRead::LsFiles | GitRead::Branch | GitRead::Config => &[],
        }
    }
}

impl ReadOnlyGit {
    /// Adds `-c key=value` ahead of the subcommand. For the caller's own
    /// settings, never for a value the repository chose.
    pub fn config(mut self, key: &str, value: &str) -> Self {
        self.0.arg("-c").arg(format!("{key}={value}"));
        self
    }

    /// The command for `read` with its guards. Append the caller's options;
    /// one that undoes a guard, such as `--ignore-submodules=none`,
    /// `--ext-diff`, `--textconv` or `--recurse-submodules`, lets the
    /// repository run a program again.
    pub fn command(mut self, read: GitRead) -> Command {
        self.0.arg(read.name()).args(read.guards());
        self.0
    }
}

/// [`workspace_git`] for the git program `git`.
fn workspace_git_with(
    git: &std::ffi::OsStr,
    root: &Path,
    guard: LazyFetchGuard,
) -> Option<Command> {
    // Git follows the repository's includes, expanding their paths and
    // conditions, as soon as it reads its config. So the repository's own
    // config files are first read here, each without its includes, and their
    // includes followed here: a `~name` among them is refused before git
    // reads them.
    if repository_config_names_a_user(git, root)? {
        return None;
    }
    // Every config key git reads for this repository, from every scope and
    // included file. `git config` alone reads the file `GIT_CONFIG` names in
    // their place, so that variable is dropped. The keys are matched here,
    // byte for byte: git's own `--get-regexp` passes over a key holding a byte
    // its locale cannot decode, so a repository could hide a filter or a
    // remote from it.
    let listed = output_within_timeout(
        Command::new(git)
            .arg("-C")
            .arg(root)
            .args(["config", "--includes", "--null", "--show-scope", "--list"])
            .env_remove("GIT_CONFIG")
            .stdin(std::process::Stdio::null())
            .suppress_windows_console(),
        GIT_SNAPSHOT_TIMEOUT,
    )?;
    // Refuse the snapshot if the listing fails, rather than running status
    // with an incomplete set of overrides.
    if !listed.status.success() {
        return None;
    }
    let mut drivers = BTreeMap::new();
    let mut filter_keys = 0;
    // Each entry is its scope, then its key and, unless it has none, its value.
    let mut fields = listed.stdout.split(|byte| *byte == 0);
    while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
        let (key, value) = match entry.iter().position(|byte| *byte == b'\n') {
            Some(newline) => (&entry[..newline], Some(&entry[newline + 1..])),
            None => (entry, None),
        };
        // The repository's own config, with the files it includes, cannot
        // make git look up a user. The machine's and the user's config are
        // trusted.
        if matches!(scope, b"local" | b"worktree") && names_a_user(key, value) {
            return None;
        }
        // Git prints a key as `section.name` or `section.subsection.name`, with
        // the section and the name in lower case. Only a subsection holds dots.
        let Some(first) = key.iter().position(|byte| *byte == b'.') else {
            continue;
        };
        let last = key.iter().rposition(|byte| *byte == b'.').unwrap_or(first);
        match (&key[..first], &key[last + 1..]) {
            (b"filter", b"clean" | b"smudge" | b"process" | b"required") => {
                if filter_keys == 256 {
                    return None;
                }
                filter_keys += 1;
                drivers.insert(std::str::from_utf8(&key[..last]).ok()?, ());
            }
            // Any of these keys can make a promisor remote, with or without a
            // remote name, and nothing on the command line switches one off.
            // Whatever its value, a git that neither takes `--no-lazy-fetch`
            // nor honours `GIT_NO_LAZY_FETCH` gives the repository no snapshot.
            (b"remote", b"promisor" | b"partialclonefilter") | (b"extensions", b"partialclone")
                if guard == LazyFetchGuard::NoPromisorRemote =>
            {
                return None;
            }
            _ => {}
        }
    }
    let mut cmd = Command::new(git);
    cmd.arg("-C")
        .arg(root)
        .args(["-c", "core.fsmonitor=", "-c", "log.showSignature=false"])
        // A long status lists a submodule's commits by running git inside it,
        // `diff.submodule=diff` diffs inside one, and `submodule.recurse`
        // sends the commands that honour it into every submodule.
        .args([
            "-c",
            "status.submoduleSummary=false",
            "-c",
            "diff.submodule=short",
            "-c",
            "submodule.recurse=false",
        ])
        .arg("--no-optional-locks")
        .stdin(std::process::Stdio::null())
        .suppress_windows_console();
    match guard {
        LazyFetchGuard::Flag => cmd.arg("--no-lazy-fetch"),
        // A second barrier. Git 2.39.4, 2.40.2, 2.41.1, 2.42.2, 2.43.4, 2.44.1
        // and the releases after each refuse to fetch when this is set; the
        // ones before them ignore it.
        LazyFetchGuard::NoPromisorRemote | LazyFetchGuard::NoLazyFetchEnv => {
            cmd.env("GIT_NO_LAZY_FETCH", "1")
        }
    };
    let mut config_count = 0;
    for driver in drivers.keys() {
        for (setting, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            // -c splits on '=', which is also valid inside a driver name.
            // Indexed environment entries keep the key separate from its value.
            cmd.env(
                format!("GIT_CONFIG_KEY_{config_count}"),
                format!("{driver}.{setting}"),
            )
            .env(format!("GIT_CONFIG_VALUE_{config_count}"), value);
            config_count += 1;
        }
    }
    cmd.env("GIT_CONFIG_COUNT", config_count.to_string())
        .env_remove("GIT_CONFIG_PARAMETERS");
    Some(cmd)
}

type ConfigEntry = (Vec<u8>, Option<Vec<u8>>);

struct GitDirs {
    git_dir: PathBuf,
    common_dir: PathBuf,
    git_dir_candidates: Vec<PathBuf>,
}

fn includeif_condition(key: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = key.strip_prefix(b"includeif.")?;
    let dot = rest.iter().rposition(|byte| *byte == b'.')?;
    Some((&rest[..dot], &rest[dot + 1..]))
}

/// Whether git would expand the value, or an include's `gitdir` or
/// `worktree` condition, as a path that begins `~name`: git finds that user's
/// home through `getpwnam`, which can ask a directory service about a name
/// the repository chose. Any value counts, as git takes many keys as paths.
/// Git tests an `includeIf` condition whatever the variable under it.
fn names_a_user(key: &[u8], value: Option<&[u8]>) -> bool {
    let condition = includeif_condition(key).and_then(|(condition, _)| {
        [&b"gitdir:"[..], b"gitdir/i:", b"worktree:", b"worktree/i:"]
            .iter()
            .find_map(|prefix| condition.strip_prefix(*prefix))
    });
    value.into_iter().chain(condition).any(|path| {
        // Git 2.52 and later take a path marked optional on path-typed settings.
        let path = path.strip_prefix(b":(optional)").unwrap_or(path);
        path.len() > 1 && path[0] == b'~' && path[1] != b'/'
    })
}

/// Git's limit on nested includes.
const MAX_INCLUDE_DEPTH: usize = 10;

fn trim_trailing_crlf(mut bytes: &[u8]) -> &[u8] {
    while let Some((&last, rest)) = bytes.split_last() {
        if last == b'\n' || last == b'\r' {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn bytes_to_path(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

fn path_to_slash_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().replace('\\', "/").into_bytes()
    }
}

fn parse_git_bool(value: Option<&[u8]>) -> Option<bool> {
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

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => match out.last() {
                Some(std::path::Component::Normal(_)) => {
                    out.pop();
                }
                Some(std::path::Component::RootDir | std::path::Component::Prefix(_)) => {}
                _ => out.push(comp),
            },
            _ => out.push(comp),
        }
    }
    if out.is_empty() {
        PathBuf::from(".")
    } else {
        out.iter().collect()
    }
}

fn lexical_parent(file: &Path) -> PathBuf {
    match file.parent() {
        Some(p) if !p.as_os_str().is_empty() => lexical_normalize(p),
        _ => PathBuf::new(),
    }
}

fn read_gitfile(file: &Path) -> Option<PathBuf> {
    let meta = std::fs::metadata(file).ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let bytes = std::fs::read(file).ok()?;
    let rest = bytes.strip_prefix(b"gitdir: ")?;
    let target = trim_trailing_crlf(rest);
    if target.is_empty() {
        return None;
    }
    let target_path = bytes_to_path(target)?;
    Some(lexical_normalize(
        &file.parent().unwrap_or(Path::new("")).join(target_path),
    ))
}

fn resolve_commondir(git_dir: &Path) -> Option<Option<PathBuf>> {
    let commondir = git_dir.join("commondir");
    match std::fs::metadata(&commondir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
        Ok(meta) if !meta.is_file() => None,
        Ok(_) => {
            let bytes = std::fs::read(&commondir).ok()?;
            let trimmed = trim_trailing_crlf(&bytes);
            if trimmed.is_empty() {
                return None;
            }
            Some(Some(lexical_normalize(
                &git_dir.join(bytes_to_path(trimmed)?),
            )))
        }
    }
}

fn parse_head_branch(head: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(head).ok()?;
    if meta.file_type().is_symlink() {
        let target = path_to_slash_bytes(&std::fs::read_link(head).ok()?);
        return target.strip_prefix(b"refs/heads/").map(|b| b.to_vec());
    }
    if !meta.is_file() {
        return None;
    }
    let bytes = std::fs::read(head).ok()?;
    let trimmed = trim_trailing_crlf(&bytes);
    let after_ref = trimmed.strip_prefix(b"ref:")?;
    let mut i = 0;
    while i < after_ref.len() && matches!(after_ref[i], b' ' | b'\t') {
        i += 1;
    }
    after_ref[i..]
        .strip_prefix(b"refs/heads/")
        .filter(|b| !b.iter().any(|c| matches!(c, b'\0' | b'\n' | b'\r')))
        .map(|b| b.to_vec())
}

fn is_valid_head(head: &Path) -> bool {
    is_valid_head_with(head, |p| std::fs::read(p))
}

fn is_valid_head_with(
    head: &Path,
    read_head: impl FnOnce(&Path) -> std::io::Result<Vec<u8>>,
) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(head) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return std::fs::read_link(head)
            .map(|target| path_to_slash_bytes(&target).starts_with(b"refs/"))
            .unwrap_or(false);
    }
    if !meta.is_file() {
        return false;
    }
    let Ok(bytes) = read_head(head) else {
        return false;
    };
    let first_line = match bytes.iter().position(|&b| b == b'\n') {
        Some(nl) => &bytes[..nl],
        None => &bytes,
    };
    let trimmed = first_line.strip_suffix(b"\r").unwrap_or(first_line);
    if let Some(after_ref) = trimmed.strip_prefix(b"ref:") {
        let mut i = 0;
        while i < after_ref.len() && matches!(after_ref[i], b' ' | b'\t') {
            i += 1;
        }
        let target = &after_ref[i..];
        return target.starts_with(b"refs/")
            && !target.iter().any(|b| matches!(b, b'\0' | b'\n' | b'\r'));
    }
    matches!(trimmed.len(), 40 | 64) && trimmed.iter().all(u8::is_ascii_hexdigit)
}

fn is_git_directory(dir: &Path, root: &Path) -> Option<bool> {
    if !is_valid_head(&dir.join("HEAD")) {
        return Some(false);
    }
    let common = if let Some(gcd) = std::env::var_os("GIT_COMMON_DIR").filter(|d| !d.is_empty()) {
        lexical_normalize(&root.join(gcd))
    } else {
        resolve_commondir(dir)?.unwrap_or_else(|| dir.to_path_buf())
    };
    let has_objects =
        if let Some(obj_dir) = std::env::var_os("GIT_OBJECT_DIRECTORY").filter(|d| !d.is_empty()) {
            lexical_normalize(&root.join(obj_dir)).is_dir()
        } else {
            common.join("objects").is_dir()
        };
    Some(has_objects && common.join("refs").is_dir())
}

fn simplify_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(s) = path.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

fn canonicalize_clean(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(simplify_windows_verbatim)
}

fn push_unique_path(paths: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !paths.contains(&candidate) {
        paths.push(candidate);
    }
}

/// The git and common folders that git's discovery finds from `root`.
fn find_git_dirs(root: &Path) -> Option<Option<GitDirs>> {
    find_git_dirs_with(
        root,
        |p| std::fs::symlink_metadata(p),
        |p| std::fs::metadata(p),
    )
}

fn find_git_dirs_with(
    root: &Path,
    mut symlink_meta: impl FnMut(&Path) -> std::io::Result<std::fs::Metadata>,
    mut follow_meta: impl FnMut(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Option<Option<GitDirs>> {
    let root = canonicalize_clean(root).ok()?;
    let mut candidates = Vec::new();
    let git_dir = if let Some(env_dir) = std::env::var_os("GIT_DIR").filter(|d| !d.is_empty()) {
        let path = lexical_normalize(&root.join(env_dir));
        let resolved = match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => read_gitfile(&path)?,
            _ => path,
        };
        push_unique_path(&mut candidates, resolved.clone());
        resolved
    } else {
        let mut found = None;
        for dir in root.ancestors() {
            let dot_git = dir.join(".git");
            match symlink_meta(&dot_git) {
                Ok(lmeta) => {
                    let is_sym = lmeta.file_type().is_symlink();
                    let Ok(meta) = follow_meta(&dot_git) else {
                        if !is_sym {
                            return None;
                        }
                        if is_git_directory(dir, &root)? {
                            push_unique_path(&mut candidates, dir.to_path_buf());
                            found = Some(dir.to_path_buf());
                            break;
                        }
                        continue;
                    };
                    if meta.is_file() {
                        let resolved = read_gitfile(&dot_git)?;
                        push_unique_path(&mut candidates, resolved.clone());
                        found = Some(resolved);
                        break;
                    }
                    if meta.is_dir() && is_git_directory(&dot_git, &root)? {
                        push_unique_path(&mut candidates, dot_git.clone());
                        found = Some(dot_git);
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
            if is_git_directory(dir, &root)? {
                push_unique_path(&mut candidates, dir.to_path_buf());
                found = Some(dir.to_path_buf());
                break;
            }
        }
        match found {
            Some(gd) => gd,
            None => return Some(None),
        }
    };
    if let Ok(canon) = canonicalize_clean(&git_dir) {
        push_unique_path(&mut candidates, canon);
    }
    let common_dir = if let Some(gcd) = std::env::var_os("GIT_COMMON_DIR").filter(|d| !d.is_empty())
    {
        lexical_normalize(&root.join(gcd))
    } else {
        resolve_commondir(&git_dir)?.unwrap_or_else(|| git_dir.clone())
    };
    Some(Some(GitDirs {
        git_dir,
        common_dir,
        git_dir_candidates: candidates,
    }))
}

fn byte_eq(a: u8, b: u8, icase: bool) -> bool {
    if icase {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

fn match_posix_class(name: &[u8], ch: u8, icase: bool) -> Option<bool> {
    Some(match name {
        b"alnum" => ch.is_ascii_alphanumeric(),
        b"alpha" => ch.is_ascii_alphabetic(),
        b"blank" => matches!(ch, b' ' | b'\t'),
        b"cntrl" => ch.is_ascii_control(),
        b"digit" => ch.is_ascii_digit(),
        b"graph" => ch.is_ascii_graphic(),
        b"lower" => ch.is_ascii_lowercase() || (icase && ch.is_ascii_uppercase()),
        b"print" => ch == b' ' || ch.is_ascii_graphic(),
        b"punct" => ch.is_ascii_punctuation(),
        b"space" => matches!(ch, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c),
        b"upper" => ch.is_ascii_uppercase() || (icase && ch.is_ascii_lowercase()),
        b"xdigit" => ch.is_ascii_hexdigit(),
        _ => return None,
    })
}

fn match_char_class(pat: &[u8], ch: u8, icase: bool) -> Option<(bool, usize)> {
    let mut i = 0;
    let negated = if i < pat.len() && matches!(pat[i], b'!' | b'^') {
        i += 1;
        true
    } else {
        false
    };
    let mut matched = false;
    let mut first = true;
    while i < pat.len() {
        if pat[i] == b']' && !first {
            return Some((matched ^ negated, i + 1));
        }
        first = false;
        if pat[i..].starts_with(b"[:") {
            if let Some(end_rel) = pat[i + 2..].windows(2).position(|w| w == b":]") {
                let name = &pat[i + 2..i + 2 + end_rel];
                if match_posix_class(name, ch, icase)? {
                    matched = true;
                }
                i += 4 + end_rel;
                continue;
            }
        }
        let start = if pat[i] == b'\\' && i + 1 < pat.len() {
            i += 1;
            pat[i]
        } else {
            pat[i]
        };
        i += 1;
        if i + 1 < pat.len() && pat[i] == b'-' && pat[i + 1] != b']' {
            i += 1;
            let end = if pat[i] == b'\\' && i + 1 < pat.len() {
                i += 1;
                pat[i]
            } else {
                pat[i]
            };
            i += 1;
            let c = if icase { ch.to_ascii_lowercase() } else { ch };
            let lo = if icase {
                start.to_ascii_lowercase()
            } else {
                start
            };
            let hi = if icase { end.to_ascii_lowercase() } else { end };
            if c >= lo && c <= hi {
                matched = true;
            }
        } else if byte_eq(ch, start, icase) {
            matched = true;
        }
    }
    None
}

fn wildmatch_segment(pat: &[u8], text: &[u8], icase: bool) -> bool {
    let mut dp = vec![false; text.len() + 1];
    dp[0] = true;
    let mut i = 0;
    while i < pat.len() {
        let mut next = vec![false; text.len() + 1];
        if pat[i] == b'*' {
            while i + 1 < pat.len() && pat[i + 1] == b'*' {
                i += 1;
            }
            let mut seen = false;
            for j in 0..=text.len() {
                if dp[j] {
                    seen = true;
                }
                next[j] = seen;
            }
        } else if pat[i] == b'?' {
            next[1..=text.len()].copy_from_slice(&dp[..text.len()]);
        } else if pat[i] == b'\\' {
            if i + 1 >= pat.len() {
                return false;
            }
            i += 1;
            let lit = pat[i];
            for j in 0..text.len() {
                if dp[j] && byte_eq(text[j], lit, icase) {
                    next[j + 1] = true;
                }
            }
        } else if pat[i] == b'[' {
            let Some((_, consumed)) = match_char_class(&pat[i + 1..], 0, icase) else {
                return false;
            };
            for j in 0..text.len() {
                if dp[j]
                    && match_char_class(&pat[i + 1..], text[j], icase).is_some_and(|(hit, _)| hit)
                {
                    next[j + 1] = true;
                }
            }
            i += consumed;
        } else {
            let lit = pat[i];
            for j in 0..text.len() {
                if dp[j] && byte_eq(text[j], lit, icase) {
                    next[j + 1] = true;
                }
            }
        }
        dp = next;
        i += 1;
    }
    dp[text.len()]
}

fn wildmatch_pathname(pat: &[u8], text: &[u8], icase: bool) -> bool {
    let p_segs: Vec<&[u8]> = pat.split(|b| *b == b'/').collect();
    let t_segs: Vec<&[u8]> = text.split(|b| *b == b'/').collect();
    let mut dp = vec![false; t_segs.len() + 1];
    dp[0] = true;
    for (idx, p) in p_segs.iter().enumerate() {
        let mut next = vec![false; t_segs.len() + 1];
        if *p == b"**" {
            let is_last = idx + 1 == p_segs.len();
            let mut seen = false;
            for j in 0..=t_segs.len() {
                if !is_last && dp[j] {
                    seen = true;
                }
                if seen {
                    next[j] = true;
                }
                if is_last && dp[j] {
                    seen = true;
                }
            }
        } else {
            for j in 0..t_segs.len() {
                if dp[j] && wildmatch_segment(p, t_segs[j], icase) {
                    next[j + 1] = true;
                }
            }
        }
        dp = next;
    }
    dp[t_segs.len()]
}

fn git_home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(home));
    }
    #[cfg(windows)]
    if let (Some(mut drive), Some(path)) = (
        std::env::var_os("HOMEDRIVE").filter(|v| !v.is_empty()),
        std::env::var_os("HOMEPATH").filter(|v| !v.is_empty()),
    ) {
        drive.push(path);
        return Some(PathBuf::from(drive));
    }
    std::env::home_dir()
}

fn join_slash_pattern(base: &Path, rest: &[u8]) -> Vec<u8> {
    let mut out = path_to_slash_bytes(base);
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(rest);
    out
}

fn gitdir_condition_matches(
    raw_pat: &[u8],
    config_file: &Path,
    candidates: &[PathBuf],
    icase: bool,
) -> bool {
    gitdir_condition_matches_with_home(raw_pat, config_file, candidates, icase, git_home_dir)
}

fn gitdir_condition_matches_with_home(
    raw_pat: &[u8],
    config_file: &Path,
    candidates: &[PathBuf],
    icase: bool,
    home_dir: impl FnOnce() -> Option<PathBuf>,
) -> bool {
    let patterns: Vec<Vec<u8>> = if let Some(rest) = raw_pat.strip_prefix(b"~/") {
        let Some(home) = home_dir() else {
            return true;
        };
        let mut bases = vec![lexical_normalize(&home)];
        if let Ok(canon) = canonicalize_clean(&home) {
            push_unique_path(&mut bases, canon);
        }
        bases
            .into_iter()
            .map(|base| join_slash_pattern(&base, rest))
            .collect()
    } else if let Some(rest) = raw_pat.strip_prefix(b"./") {
        let mut bases = vec![lexical_parent(config_file)];
        let canon = canonical_parent(config_file);
        if !canon.as_os_str().is_empty() {
            push_unique_path(&mut bases, canon);
        }
        bases
            .into_iter()
            .map(|base| join_slash_pattern(&base, rest))
            .collect()
    } else {
        vec![raw_pat.to_vec()]
    };

    let icase = icase || cfg!(windows);
    patterns.iter().any(|pat| {
        let is_abs = pat.starts_with(b"/")
            || (cfg!(windows)
                && pat.len() >= 3
                && pat[0].is_ascii_alphabetic()
                && pat[1] == b':'
                && pat[2] == b'/');
        let mut final_pat = Vec::new();
        if !is_abs {
            final_pat.extend_from_slice(b"**/");
        }
        final_pat.extend_from_slice(pat);
        if final_pat.ends_with(b"/") {
            final_pat.extend_from_slice(b"**");
        }
        candidates
            .iter()
            .any(|gd| wildmatch_pathname(&final_pat, &path_to_slash_bytes(gd), icase))
    })
}

fn canonical_parent(file: &Path) -> PathBuf {
    let parent = file.parent().unwrap_or(Path::new(""));
    if parent.as_os_str().is_empty() {
        PathBuf::new()
    } else {
        canonicalize_clean(parent).unwrap_or_else(|_| parent.to_path_buf())
    }
}

fn list_config_file<'a>(
    git: &std::ffi::OsStr,
    real: &Path,
    cache: &'a mut HashMap<PathBuf, Vec<ConfigEntry>>,
) -> Option<&'a [ConfigEntry]> {
    if !cache.contains_key(real) {
        #[cfg(unix)]
        let no_repo_git_dir = PathBuf::from("/dev/null/no-repository");
        #[cfg(not(unix))]
        let no_repo_git_dir = std::env::current_exe()
            .map(|exe| simplify_windows_verbatim(exe).join("no-repository"))
            .unwrap_or_else(|_| real.join("no-repository"));
        let listed = output_within_timeout(
            Command::new(git)
                .args(["config", "--no-includes", "--null", "--list", "--file"])
                .arg(real)
                // Never allow repo/env discovery when listing a single file.
                .env("GIT_DIR", &no_repo_git_dir)
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_OBJECT_DIRECTORY")
                .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_CONFIG")
                .env_remove("GIT_CONFIG_GLOBAL")
                .env_remove("GIT_CONFIG_SYSTEM")
                .env_remove("GIT_CONFIG_PARAMETERS")
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_CONFIG_NOSYSTEM")
                .stdin(Stdio::null())
                .suppress_windows_console(),
            GIT_SNAPSHOT_TIMEOUT,
        )?;
        if !listed.status.success() {
            return None;
        }
        let entries = listed
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .map(|entry| match entry.iter().position(|byte| *byte == b'\n') {
                Some(newline) => (
                    entry[..newline].to_vec(),
                    Some(entry[newline + 1..].to_vec()),
                ),
                None => (entry.to_vec(), None),
            })
            .collect();
        cache.insert(real.to_path_buf(), entries);
    }
    cache.get(real).map(Vec::as_slice)
}

/// Whether the config of the repository git would find from `root`, or a
/// file it actively includes, names a user (see [`names_a_user`]). Each file
/// is listed by `git config --file --no-includes`, isolated from repository
/// discovery and config environment variables; active includes are followed
/// here. `Some(false)` outside a repository; `None` when a file or target is
/// invalid or includes nest past Git's depth limit.
fn repository_config_names_a_user(git: &std::ffi::OsStr, root: &Path) -> Option<bool> {
    let Some(dirs) = find_git_dirs(root)? else {
        return Some(false);
    };
    let head_branch = parse_head_branch(&dirs.git_dir.join("HEAD"));
    let mut cache: HashMap<PathBuf, Vec<ConfigEntry>> = HashMap::new();
    let mut visited: HashSet<(PathBuf, PathBuf)> = HashSet::new();

    // Check `extensions.worktreeConfig` directly in `common_dir/config` (Git
    // ignores `extensions.worktreeConfig` set only via includes).
    let common_config = dirs.common_dir.join("config");
    let mut worktree_config = false;
    let mut reftable_storage = false;
    match std::fs::metadata(&common_config) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
        Ok(meta) if !meta.is_file() => return None,
        Ok(_) => {
            let real = canonicalize_clean(&common_config).ok()?;
            let entries = list_config_file(git, &real, &mut cache)?;
            for (key, value) in entries {
                if key == b"extensions.worktreeconfig" {
                    worktree_config = parse_git_bool(value.as_deref())?;
                } else if key == b"extensions.refstorage"
                    && value
                        .as_deref()
                        .is_some_and(|v| v.eq_ignore_ascii_case(b"reftable"))
                {
                    reftable_storage = true;
                }
            }
        }
    }
    let reftable_active = reftable_storage
        || head_branch.as_deref() == Some(b".invalid")
        || dirs.common_dir.join("reftable").is_dir();

    let mut pending = vec![(common_config, 0usize)];
    if worktree_config {
        pending.push((dirs.git_dir.join("config.worktree"), 0));
    }

    while let Some((file, depth)) = pending.pop() {
        match std::fs::metadata(&file) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
            Ok(meta) if !meta.is_file() => return None,
            Ok(_) => {}
        }
        if depth > MAX_INCLUDE_DEPTH {
            return None;
        }
        let real = canonicalize_clean(&file).ok()?;
        let parent = lexical_parent(&file);
        if !visited.insert((real.clone(), parent)) {
            continue;
        }
        let entries: Vec<ConfigEntry> = list_config_file(git, &real, &mut cache)?.to_vec();
        for (key, value) in entries {
            if names_a_user(&key, value.as_deref()) {
                return Some(true);
            }
            if key == b"include.path" {
                let value = value.as_deref()?;
                pending.push((include_path(&file, value)?, depth + 1));
            } else if let Some((cond, var)) = includeif_condition(&key) {
                if var != b"path" {
                    continue;
                }
                let value = value.as_deref()?;
                let target = include_path(&file, value)?;
                if let Some(pat) = cond.strip_prefix(b"gitdir:") {
                    if gitdir_condition_matches(pat, &file, &dirs.git_dir_candidates, false) {
                        pending.push((target, depth + 1));
                    }
                } else if let Some(pat) = cond.strip_prefix(b"gitdir/i:") {
                    if gitdir_condition_matches(pat, &file, &dirs.git_dir_candidates, true) {
                        pending.push((target, depth + 1));
                    }
                } else if let Some(pat) = cond.strip_prefix(b"onbranch:") {
                    if reftable_active {
                        pending.push((target, depth + 1));
                    } else if let Some(branch) = &head_branch {
                        let mut full_pat = pat.to_vec();
                        if full_pat.ends_with(b"/") {
                            full_pat.extend_from_slice(b"**");
                        }
                        if wildmatch_pathname(&full_pat, branch, false) {
                            pending.push((target, depth + 1));
                        }
                    }
                } else {
                    // Git speculatively parses `hasconfig:remote.*.url:` targets
                    // (expanding their nested includes and `~name`) even when
                    // unmatched, and future conditions must also fail closed.
                    pending.push((target, depth + 1));
                }
            }
        }
    }
    Some(false)
}

/// The file an include in `file` names, resolved as git resolves it: `~/`
/// under the home folder, or a path relative to `file`'s folder.
fn include_path(file: &Path, value: &[u8]) -> Option<PathBuf> {
    if let Some(mut rest) = value.strip_prefix(b"~/") {
        while let Some((&first, tail)) = rest.split_first() {
            #[cfg(windows)]
            let is_sep = first == b'/' || first == b'\\';
            #[cfg(not(windows))]
            let is_sep = first == b'/';
            if is_sep {
                rest = tail;
            } else {
                break;
            }
        }
        let home = git_home_dir()?;
        if rest.is_empty() {
            return Some(lexical_normalize(&home));
        }
        return Some(lexical_normalize(&home.join(bytes_to_path(rest)?)));
    }
    if value == b"~" {
        return git_home_dir().map(|home| lexical_normalize(&home));
    }
    Some(lexical_normalize(
        &file
            .parent()
            .unwrap_or(Path::new(""))
            .join(bytes_to_path(value)?),
    ))
}

/// A `git` command for reading the repository at `root` that its own
/// configuration cannot use to run a program, as for the snapshot, or `None`
/// when the installed git is older than 2.39.1 or the configuration cannot
/// be read. Name its subcommand with [`ReadOnlyGit::command`] and run it with
/// [`output_within_timeout`].
pub fn read_only_git(root: &Path) -> Option<ReadOnlyGit> {
    workspace_git(root, lazy_fetch_guard()?)
}

/// How long one git call of the snapshot may take. A config key can name a
/// FIFO (`include.path`, `mailmap.file`), and git then waits for a writer
/// that never comes.
pub const GIT_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);

/// The command's exit status and standard output, or `None` when it cannot
/// start, outlasts `timeout` (it is then killed) or leaves its output open
/// past it.
///
/// shortcut: only git itself is killed, so a process git started and left
/// blocked keeps running, and so does the thread reading the output it
/// holds open; killing git's process group would end both.
pub fn output_within_timeout(cmd: &mut Command, timeout: Duration) -> Option<Output> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // Read whilst waiting, so a full pipe cannot stall git.
    let (read, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = read.send(stdout.read_to_end(&mut buf).map(|_| buf));
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    // A process git started can hold the output open after git exits.
    let stdout = output
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?
        .ok()?;
    Some(Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

#[cfg(test)]
mod tests;
