use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=HERMES_BUILD_GIT_SHA");
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");

    if let Ok(build_sha) = std::env::var("HERMES_BUILD_GIT_SHA") {
        let trimmed = build_sha.trim();
        if !trimmed.is_empty() {
            println!(
                "cargo:rustc-env=HERMES_BUILD_GIT_SHA={}",
                short_sha(trimmed)
            );
        }
        return;
    }

    if let Ok(github_sha) = std::env::var("GITHUB_SHA") {
        let trimmed = github_sha.trim();
        if !trimmed.is_empty() {
            println!(
                "cargo:rustc-env=HERMES_BUILD_GIT_SHA={}",
                short_sha(trimmed)
            );
            return;
        }
    }

    // Cargo runs build scripts from the package directory.
    if let Some(sha) = checkout_sha(Path::new("../..")) {
        println!("cargo:rustc-env=HERMES_BUILD_GIT_SHA={sha}");
    }
}

fn short_sha(raw: &str) -> String {
    raw.chars().take(12).collect()
}

fn checkout_sha(root: &Path) -> Option<String> {
    // An unpacked source archive must not inherit an enclosing checkout's SHA.
    let metadata = root.join(".git");
    if metadata.is_file() {
        // A linked checkout can be redirected to a different Git directory.
        println!("cargo:rerun-if-changed={}", metadata.display());
    } else if !metadata.join("HEAD").is_file() {
        // A source export has no revision to keep fresh. Watching its
        // missing metadata would rebuild this crate on every run.
        return None;
    }
    let output = Command::new("git")
        .args([
            "rev-parse",
            "--git-path",
            "HEAD",
            "--git-common-dir",
            "--short=12",
            "HEAD",
        ])
        .current_dir(root)
        .output();
    if let Ok(output) = output {
        if let Some(sha) = watch_checkout(root, &output.stdout) {
            return parse_sha(sha, output.status.success());
        }
    }
    // Cargo cannot track a path it cannot represent, but Git may still
    // print the revision alone.
    let plain = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(root)
        .output()
        .ok();
    let sha = plain.and_then(|plain| {
        let sha = std::str::from_utf8(&plain.stdout).ok()?.trim();
        parse_sha(sha, plain.status.success())
    });
    if let Some(path) = retry_watch(&metadata, sha.is_some()) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    sha
}

// A missing path makes Cargo run this script on every build. That keeps a
// revision fresh when its paths cannot be watched. Without a revision, for
// example without Git, watch only a HEAD that exists.
fn retry_watch(metadata: &Path, stamped: bool) -> Option<PathBuf> {
    if stamped {
        return Some(PathBuf::from(".git/retry-revision"));
    }
    let head = metadata.join("HEAD");
    head.is_file().then_some(head)
}

// Git can print relative paths, and prints both paths even before the first
// commit. Watch those paths once, without forcing an unborn checkout to retry.
fn watch_checkout<'a>(root: &Path, stdout: &'a [u8]) -> Option<&'a str> {
    let mut lines = std::str::from_utf8(stdout).ok()?.lines();
    let head = root.join(lines.next()?);
    let common = root.join(lines.next()?);
    if !head.is_file() || !common.is_dir() {
        return None;
    }
    let sha = lines.next().unwrap_or_default();
    if lines.next().is_some() {
        return None;
    }
    for path in git_watch_paths(&head, &common) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    Some(sha)
}

fn parse_sha(sha: &str, success: bool) -> Option<String> {
    (success && !sha.is_empty() && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| sha.to_owned())
}

fn symbolic_ref(head: &str) -> Option<&str> {
    head.trim()
        .strip_prefix("ref:")?
        .trim_start()
        .strip_prefix("refs/")
        .filter(|r| {
            !r.is_empty()
                && Path::new(r)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
        })
}

// In a linked worktree HEAD is private and branch refs are shared. Cargo
// considers a missing watch path dirty on every build.
fn git_watch_paths(head: &Path, common: &Path) -> Vec<PathBuf> {
    let mut paths = vec![head.to_owned()];
    if let Some(link) = head
        .parent()
        .map(|dir| dir.join("commondir"))
        .filter(|p| p.is_file())
    {
        paths.push(link);
    }
    let tables = common.join("reftable/tables.list");
    if tables.is_file() {
        paths.push(tables);
        if let Some(private) = head.parent().filter(|dir| *dir != common) {
            let local = private.join("reftable/tables.list");
            if local.is_file() {
                paths.push(local);
            }
        }
        return paths;
    }
    let contents = std::fs::read_to_string(head).unwrap_or_default();
    if let Some(reference) = symbolic_ref(&contents) {
        watch_branch(&mut paths, head, common, reference);
    }
    paths
}

fn watch_branch(paths: &mut Vec<PathBuf>, head: &Path, common: &Path, reference: &str) {
    let branch = common.join("refs").join(reference);
    let under_heads = reference.starts_with("heads/");
    if under_heads && std::fs::read_to_string(&branch).is_ok_and(|text| !text.starts_with("ref:")) {
        paths.push(branch);
        return;
    }
    // A packed or unborn branch can gain a loose ref. Aliases and
    // custom HEADs can also move elsewhere in either ref store.
    let heads = common.join("refs/heads");
    let broad = !under_heads || branch.exists();
    let refs = if !broad && heads.is_dir() {
        heads
    } else {
        common.join("refs")
    };
    paths.extend(
        [refs, common.join("packed-refs")]
            .into_iter()
            .filter(|p| p.exists()),
    );
    if let Some(dir) = head.parent().filter(|dir| broad && *dir != common) {
        let private = dir.join("refs");
        paths.push(if private.is_dir() {
            private
        } else {
            dir.to_owned()
        });
    }
}
