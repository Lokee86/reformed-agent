//! The release signature (`cosign`), the `SHA256SUMS` list, and running a helper
//! program under a time limit.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use hermes_core::AgentError;

use super::{refused, DEFAULT_REPO};

/// The first `name` in an absolute `PATH` folder; relative entries such as `.` are skipped.
pub(super) fn find_on_path(name: &str, path: Option<OsString>) -> Option<PathBuf> {
    std::env::split_paths(&path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Runs `command` with no input, killing it once `limit` passes.
pub(super) async fn run(
    mut command: tokio::process::Command,
    limit: Duration,
) -> Result<Output, String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // On Unix a newly staged file can briefly have a writer. Retry only a
    // failed launch. A started process, including its output, is never replayed.
    let deadline = tokio::time::Instant::now() + limit;
    let expired = || format!("did not finish within {} s", limit.as_secs());
    let mut delay = 5;
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(expired());
        }
        match command.spawn() {
            Ok(child) => {
                return tokio::time::timeout_at(deadline, child.wait_with_output())
                    .await
                    .map_err(|_| expired())?
                    .map_err(|e| format!("could not run ({e})"))
            }
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && delay <= 80 => {
                let wake = tokio::time::Instant::now() + Duration::from_millis(delay);
                tokio::time::sleep_until(wake.min(deadline)).await;
                delay *= 2;
            }
            Err(e) => return Err(format!("could not run ({e})")),
        }
    }
}

/// Refuses a cosign that could accept a forged signature bundle. Before 3.1.3 (2.6.5 on
/// the 2 line) `verify-blob` accepts a legacy bundle that carries a bare public key and
/// ignores the pinned identity (GHSA-fx35-mq7g-6g98), and the bundle comes from the
/// network. The releases are still signed in that legacy shape, so the bundle itself
/// cannot be refused; the program that reads it must be a fixed one.
async fn require_fixed_cosign(cosign: &Path, limit: Duration) -> Result<(), AgentError> {
    let mut command = tokio::process::Command::new(cosign);
    command.arg("version");
    let output = run(command, limit)
        .await
        .map_err(|e| refused(format!("cosign at {} {e}", cosign.display())))?;
    if output.status.success() && is_fixed(&String::from_utf8_lossy(&output.stdout)) {
        return Ok(());
    }
    Err(refused(format!(
        "cosign at {} is older than 3.1.3 (2.6.5 on the 2 line) or its version could not \
         be read. Those releases can accept a forged signature (GHSA-fx35-mq7g-6g98). \
         Update cosign and run this again.",
        cosign.display()
    )))
}

/// Whether `cosign version` output has a `GitVersion:` line naming a fixed release.
fn is_fixed(output: &str) -> bool {
    let parts = output
        .lines()
        .find_map(|line| line.strip_prefix("GitVersion:"))
        .map(|v| {
            v.trim()
                .trim_start_matches('v')
                .split('.')
                .map(|part| part.parse::<u32>().ok())
                .collect::<Option<Vec<_>>>()
        });
    let Some(Some(parts)) = parts else {
        return false;
    };
    let &[major, minor, patch] = parts.as_slice() else {
        return false;
    };
    let version = (major, minor, patch);
    version >= (3, 1, 3) || ((2, 6, 5)..(3, 0, 0)).contains(&version)
}

/// Runs `cosign verify-blob` with the identity and issuer `scripts/install.sh` uses.
pub(super) async fn signature(
    cosign: &Path,
    limit: Duration,
    sums: &[u8],
    bundle: &[u8],
    tag: &str,
) -> Result<(), AgentError> {
    require_fixed_cosign(cosign, limit).await?;
    let (_work, sums_path, bundle_path, cache) = write_inputs(sums, bundle)?;
    let identity = format!(
        "^https://github\\.com/{}/\\.github/workflows/release\\.yml@refs/tags/{}$",
        regex_escape(DEFAULT_REPO),
        regex_escape(tag)
    );
    println!(
        "Checking the SHA256SUMS signature with {}",
        cosign.display()
    );
    let mut command = tokio::process::Command::new(cosign);
    command
        .arg("verify-blob")
        .arg("--bundle")
        .arg(&bundle_path)
        .args(["--certificate-identity-regexp", &identity])
        .args([
            "--certificate-oidc-issuer",
            "https://token.actions.githubusercontent.com",
        ])
        .arg(&sums_path);
    confine(&mut command, &cache);
    let output = run(command, limit)
        .await
        .map_err(|e| refused(format!("cosign at {} {e}", cosign.display())))?;
    if output.status.success() {
        return Ok(());
    }
    Err(refused(format!(
        "SHA256SUMS is not signed by {DEFAULT_REPO}'s release workflow for {tag} \
         (current releases need cosign 3.0 or later):\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )))
}

/// Variable prefixes through which cosign takes its trust root, flags and transparency log.
const TRUST_ROOT_PREFIXES: [&str; 3] = ["COSIGN_", "SIGSTORE_", "TUF_"];

/// Strips every variable cosign could read a trust root or flag from (the caller's
/// environment or a `.env` file), and points its trust-root cache at `cache`, so it
/// starts from its embedded root whatever `$HOME` holds.
fn confine(command: &mut tokio::process::Command, cache: &Path) {
    for (name, _) in std::env::vars_os() {
        let bytes = name.as_encoded_bytes();
        if TRUST_ROOT_PREFIXES
            .iter()
            .any(|prefix| bytes.starts_with(prefix.as_bytes()))
        {
            command.env_remove(name);
        }
    }
    command.env("TUF_ROOT", cache);
}

/// Writes cosign's inputs into a fresh folder only this user can open, with an empty
/// trust-root cache folder beside them. All go when the returned folder is dropped.
fn write_inputs(
    sums: &[u8],
    bundle: &[u8],
) -> Result<(tempfile::TempDir, PathBuf, PathBuf, PathBuf), AgentError> {
    let mut private = tempfile::Builder::new();
    #[cfg(unix)]
    private.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let work = private
        .prefix("hermes-update-")
        .tempdir()
        .map_err(|e| AgentError::Io(e.to_string()))?;
    let sums_path = work.path().join("SHA256SUMS");
    let bundle_path = work.path().join("SHA256SUMS.sigstore.json");
    let cache = work.path().join("trust-root-cache");
    std::fs::write(&sums_path, sums)
        .and_then(|()| std::fs::write(&bundle_path, bundle))
        .and_then(|()| std::fs::create_dir(&cache))
        .map_err(|e| AgentError::Io(e.to_string()))?;
    Ok((work, sums_path, bundle_path, cache))
}

/// Escapes as `regex_escape` in `scripts/install.sh` does, so cosign gets the same pattern.
pub(super) fn regex_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "[]\\.*^$(){}+?|".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Strict `sha256sum` output: every line `<64 hex>  <name>` or `<64 hex> *<name>`.
pub(super) fn expected_sha256(sums: &[u8], asset: &str) -> Result<String, AgentError> {
    let malformed = || refused("SHA256SUMS has a malformed line");
    let mut found = None;
    for line in String::from_utf8_lossy(sums).lines() {
        let hash = line
            .get(..64)
            .filter(|hash| hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(malformed)?;
        let name = line
            .get(64..)
            .and_then(|rest| rest.strip_prefix("  ").or_else(|| rest.strip_prefix(" *")))
            .ok_or_else(malformed)?;
        if name == asset && found.replace(hash.to_ascii_lowercase()).is_some() {
            return Err(refused(format!("SHA256SUMS lists {asset} more than once")));
        }
    }
    found.ok_or_else(|| refused(format!("{asset} is not listed in SHA256SUMS")))
}
