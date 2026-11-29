const CLI_NAMES: [&str; 2] = ["hermes-agent-ultra", "hermes-ultra"];

fn canonical_or_raw(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Each CLI executable on `path` in search order, flagged when it is found
/// before `running` (or at all, when `running` is not on PATH). Copies that
/// resolve to `running`, such as symlinks, and copies beside it are never
/// flagged. Only paths are compared, so a hard link to `running` in another
/// directory counts as another binary.
fn cli_binaries_on_path(
    path: &std::ffi::OsStr,
    pathext: Option<&str>,
    running: &Path,
) -> Vec<(PathBuf, bool)> {
    let exts: Vec<&str> = pathext.map_or(vec![""], |exts| pathext_extensions(exts).collect());
    let mut dirs_seen = std::collections::HashSet::new();
    let mut found = Vec::new();
    let mut running_dir = None;
    for (index, dir) in std::env::split_paths(path).enumerate() {
        // A POSIX shell reads an empty entry as the working directory; Windows skips it.
        #[cfg(unix)]
        let dir = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        let real_dir = canonical_or_raw(&dir);
        if dir.as_os_str().is_empty() || !dirs_seen.insert(real_dir.clone()) {
            continue;
        }
        // Copies under the installer's legacy aliases sit beside the running one.
        if running.parent() == Some(real_dir.as_path()) {
            running_dir.get_or_insert(index);
        }
        for name in CLI_NAMES {
            for ext in &exts {
                let file = dir.join(format!("{name}{ext}"));
                if !is_executable_file(&file) {
                    continue;
                }
                if canonical_or_raw(&file) == running {
                    running_dir.get_or_insert(index);
                }
                found.push((file, index));
            }
        }
    }
    found
        .into_iter()
        .map(|(file, index)| (file, running_dir.is_none_or(|running| index < running)))
        .collect()
}

/// How the canonical executable `exe` was installed, judged from where it lives.
fn install_route(exe: &Path, home: Option<&Path>, cargo_home: Option<&Path>) -> &'static str {
    let Some(dir) = exe.parent() else {
        return "unknown";
    };
    // `exe` is canonical, so the known locations are canonicalised before comparing.
    let cargo_bin = cargo_home
        .map(Path::to_path_buf)
        .or_else(|| home.map(|home| home.join(".cargo")))
        .map(|cargo| canonical_or_raw(&cargo.join("bin")));
    let local_bin = home.map(|home| canonical_or_raw(&home.join(".local").join("bin")));
    if exe.components().any(|part| part.as_os_str() == "Cellar") {
        "homebrew"
    } else if cargo_bin.as_deref() == Some(dir) {
        "cargo install"
    } else if dir.ends_with("Programs/ReformedAgent")
        || dir == Path::new("/usr/local/bin")
        || local_bin.as_deref() == Some(dir)
    {
        "release installer"
    } else if dir
        .ancestors()
        .any(|dir| dir.ends_with("target") && dir.with_file_name("Cargo.toml").is_file())
    {
        // A build in the checkout's default output folder.
        "source checkout"
    } else {
        "unknown"
    }
}
