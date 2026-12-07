use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{exit, Command};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

pub(super) fn candidate_targets() -> Vec<OsString> {
    let mut out: Vec<OsString> = Vec::new();
    let current_exe = std::env::current_exe()
        .ok()
        .and_then(|path| path.canonicalize().ok());

    if let Ok(explicit) = std::env::var("REFORMED_AGENT_BIN") {
        let explicit = explicit.trim();
        if !explicit.is_empty() {
            let explicit_path = PathBuf::from(explicit);
            if current_exe
                .as_ref()
                .and_then(|current| {
                    explicit_path
                        .canonicalize()
                        .ok()
                        .map(|path| path == *current)
                })
                .unwrap_or(false)
            {
                eprintln!("Ignoring REFORMED_AGENT_BIN because it points back to this wrapper.");
            } else {
                out.push(OsString::from(explicit));
            }
        }
    }

    if let Ok(current) = std::env::current_exe() {
        if let Some(dir) = current.parent() {
            let local = dir.join(format!("reformed{}", std::env::consts::EXE_SUFFIX));
            if local.exists() {
                out.push(local.into_os_string());
            }
        }
    }

    {
        let cargo_bin = hermes_config::paths::user_home_dir()
            .join(".cargo/bin")
            .join(format!("reformed{}", std::env::consts::EXE_SUFFIX));
        if cargo_bin.exists() {
            out.push(cargo_bin.into_os_string());
        }
    }

    out.push(OsString::from("reformed"));
    out
}

pub(super) fn unique_targets(candidates: Vec<OsString>) -> Vec<OsString> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for candidate in candidates {
        let key = candidate.to_string_lossy().to_string();
        if seen.insert(key) {
            out.push(candidate);
        }
    }
    out
}

pub(super) fn run_target(target: OsString, args: &[OsString]) -> String {
    #[cfg(unix)]
    let err = Command::new(&target).args(args).exec();
    #[cfg(not(unix))]
    let err = match Command::new(&target).args(args).status() {
        Ok(status) => exit(status.code().unwrap_or(1)),
        Err(err) => err,
    };
    format!("{} ({})", target.to_string_lossy(), err)
}

pub(super) fn run() -> ! {
    let mut args = std::env::args_os();
    let _ = args.next();
    let args: Vec<OsString> = args.collect();

    let launch_errors: Vec<_> = unique_targets(candidate_targets())
        .into_iter()
        .map(|target| run_target(target, &args))
        .collect();
    eprintln!(
        "Failed to launch reformed. Attempts: {}",
        launch_errors.join(" ; ")
    );
    exit(1);
}
