//! Release version check against GitHub, and `update --apply`, which installs the
//! newest release over this binary after the checks `scripts/install.sh` makes.

mod download;
mod install;
mod verify;

use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_core::AgentError;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use download::fetch;
use install::{package_manager, replace};
use verify::{expected_sha256, find_on_path};

/// The only repository `update --apply` installs from, and whose release workflow must
/// have signed what it installs. Nothing read at run time can change it.
const DEFAULT_REPO: &str = "yungSNAT/reformed-agent";
/// Names the repository the check-only `update` asks about; `--apply` refuses it.
const REPO_VARIABLE: &str = "HERMES_UPDATE_REPO";
/// The executable's name inside every release archive.
const PACKAGED_NAME: &str = "reformed";
const MAX_RELEASE_BYTES: usize = 1 << 20;
const MAX_SUMS_BYTES: usize = 64 << 10;
const MAX_BUNDLE_BYTES: usize = 1 << 20;
const MAX_ARCHIVE_BYTES: usize = 256 << 20;
const MAX_REDIRECTS: usize = 10;

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
const ASSET: Option<&str> = Some("reformed-agent-linux-x86_64.tar.gz");
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "musl"))]
const ASSET: Option<&str> = Some("reformed-agent-linux-x86_64-musl.tar.gz");
#[cfg(all(target_os = "linux", target_arch = "aarch64", target_env = "gnu"))]
const ASSET: Option<&str> = Some("reformed-agent-linux-aarch64.tar.gz");
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const ASSET: Option<&str> = Some("reformed-agent-macos-x86_64.tar.gz");
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const ASSET: Option<&str> = Some("reformed-agent-macos-aarch64.tar.gz");
#[cfg(not(any(
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "musl"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu"),
    all(
        target_os = "macos",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
)))]
const ASSET: Option<&str> = None;
// Windows replaces a running binary differently; `apply` refuses there.
#[cfg(windows)]
const _: () = assert!(ASSET.is_none());

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    name: Option<String>,
    #[serde(default)]
    prerelease: bool,
}

fn normalize_version(tag: &str) -> String {
    tag.trim().trim_start_matches('v').to_string()
}

/// Compare `tag_name` from GitHub with this binary's `CARGO_PKG_VERSION`.
pub async fn check_for_updates() -> Result<String, AgentError> {
    let repo = std::env::var(REPO_VARIABLE).unwrap_or_else(|_| DEFAULT_REPO.to_string());
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo);

    let client = reqwest::Client::builder()
        .user_agent(format!("reformed-agent/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| AgentError::Io(e.to_string()))?;

    check_release(client.get(&url), &repo).await
}

async fn check_release(request: reqwest::RequestBuilder, repo: &str) -> Result<String, AgentError> {
    let resp = request
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| AgentError::Io(format!("Update check HTTP error for {repo}: {e}")))?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(format!(
            "No published GitHub release found for repository '{}'.\n\
             Override with HERMES_UPDATE_REPO if needed.",
            repo
        ));
    }

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Ok(format!(
            "Could not reach GitHub releases for '{}': {} — {}\n\
             Set HERMES_UPDATE_REPO if your fork uses a different path.",
            repo, status, body
        ));
    }

    let rel: GitHubRelease = resp
        .json()
        .await
        .map_err(|e| AgentError::Io(format!("Update check parse error: {e}")))?;

    let remote = normalize_version(&rel.tag_name);
    let current = env!("CARGO_PKG_VERSION").to_string();

    if remote == current {
        Ok(format!(
            "Reformed Agent v{} is up to date with the latest release of {repo}, {} ({}).",
            current, rel.tag_name, rel.html_url
        ))
    } else {
        Ok(format!(
            "Reformed Agent local version: {}\n\
             Latest release of {repo}: {} ({}), {}\n\
             See {} for release notes and install instructions.",
            current,
            rel.tag_name,
            rel.name.as_deref().unwrap_or(""),
            rel.html_url,
            rel.html_url
        ))
    }
}

const COSIGN_MISSING: &str = "cosign is not on PATH, so the release signature cannot be \
     checked and nothing was installed. Install cosign 3.1.3 or later \
     (https://docs.sigstore.dev/cosign/system_config/installation/) and run \
     `reformed update --apply` again, or reinstall with scripts/install.sh.";

fn refused(reason: impl std::fmt::Display) -> AgentError {
    AgentError::Io(format!("Refusing to update: {reason}"))
}

/// Download, verify and install the newest release over this binary (`update --apply`).
pub async fn apply_update() -> Result<String, AgentError> {
    // `.env` files are loaded into the environment before any command runs, so a file in
    // the working directory could otherwise choose whose signature is accepted.
    if let Some(value) = std::env::var_os(REPO_VARIABLE) {
        return Err(refused(format!(
            "{REPO_VARIABLE} is set ({}), and `update --apply` ignores it: it installs only \
             releases signed by {DEFAULT_REPO}'s release workflow, so that no environment \
             variable or .env file can choose who signs the binary that replaces this one. \
             Unset it to update from {DEFAULT_REPO}; install a fork's build with that fork's \
             own installer.",
            value.to_string_lossy()
        )));
    }
    let exe = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| AgentError::Io(format!("cannot locate this binary: {e}")))?;
    Updater::github().apply(&exe).await
}

/// Where releases come from and how the binary is swapped. Outside tests only
/// [`Updater::github`] builds one, so production downloads are HTTPS to GitHub alone.
struct Updater {
    api: String,
    download: String,
    hosts: Vec<String>,
    https_only: bool,
    current: &'static str,
    asset: Option<&'static str>,
    cosign: Option<PathBuf>,
    /// Limits each run of cosign and of a binary's `--version`; the process is killed after.
    run_limit: Duration,
    rename: fn(&Path, &Path) -> std::io::Result<()>,
}

impl Updater {
    fn github() -> Self {
        Self {
            api: "https://api.github.com".into(),
            download: "https://github.com".into(),
            // Release downloads redirect from github.com to GitHub's asset hosts.
            hosts: [
                "api.github.com",
                "github.com",
                "objects.githubusercontent.com",
                "release-assets.githubusercontent.com",
            ]
            .map(String::from)
            .to_vec(),
            https_only: true,
            current: env!("CARGO_PKG_VERSION"),
            asset: ASSET,
            cosign: find_on_path("cosign", std::env::var_os("PATH")),
            run_limit: Duration::from_secs(300),
            rename: |from, to| std::fs::rename(from, to),
        }
    }

    async fn apply(&self, exe: &Path) -> Result<String, AgentError> {
        let asset = self.asset.ok_or_else(|| {
            refused(
                "there is no release build for this platform; on Windows run \
                 scripts/install.ps1 again, elsewhere build from source",
            )
        })?;
        if let Some(manager) = package_manager(exe) {
            return Err(refused(format!(
                "{} is managed by {manager}; update it there",
                exe.display()
            )));
        }
        let cosign = self
            .cosign
            .as_deref()
            .ok_or_else(|| refused(COSIGN_MISSING))?;
        // Held until this returns, so a second update refuses instead of interleaving.
        let _lock = install::lock(exe.parent().unwrap_or(Path::new(".")))?;

        let client = download::client(&self.hosts, self.https_only)?;
        let tag = match self.newer_release(&client).await? {
            Ok(tag) => tag,
            Err(latest) => return Ok(latest),
        };
        let base = format!("{}/{DEFAULT_REPO}/releases/download/{tag}", self.download);
        let sums = fetch(
            &client,
            &format!("{base}/SHA256SUMS"),
            "SHA256SUMS",
            MAX_SUMS_BYTES,
        )
        .await?;
        let bundle_url = format!("{base}/SHA256SUMS.sigstore.json");
        let bundle = fetch(
            &client,
            &bundle_url,
            "the SHA256SUMS signature",
            MAX_BUNDLE_BYTES,
        )
        .await?;
        verify::signature(cosign, self.run_limit, &sums, &bundle, &tag).await?;
        // Parsed from the bytes cosign was given, never read back from disk.
        let expected = expected_sha256(&sums, asset)?;
        let archive = fetch(
            &client,
            &format!("{base}/{asset}"),
            asset,
            MAX_ARCHIVE_BYTES,
        )
        .await?;
        let actual = hex::encode(Sha256::digest(&archive));
        if actual != expected {
            return Err(refused(format!(
                "{asset} does not match SHA256SUMS (expected {expected}, got {actual})"
            )));
        }
        let new_version = normalize_version(&tag);
        let previous = replace(
            exe,
            &archive,
            (self.current, &new_version),
            self.run_limit,
            self.rename,
        )
        .await?;
        Ok(format!(
            "Updated Reformed Agent v{} to {tag} at {}.\nThe previous binary is kept at {}; \
             to roll back, move it back over {}.\nRunning gateways and sessions keep \
             using the old binary until they are restarted.{}",
            self.current,
            exe.display(),
            previous.display(),
            exe.display(),
            install::separate_commands(exe)
        ))
    }

    /// The newest release's tag when it may replace this version, or the report to give
    /// when this version is already the newest.
    async fn newer_release(
        &self,
        client: &reqwest::Client,
    ) -> Result<Result<String, String>, AgentError> {
        let latest_url = format!("{}/repos/{DEFAULT_REPO}/releases/latest", self.api);
        let latest = fetch(client, &latest_url, "the latest release", MAX_RELEASE_BYTES).await?;
        let release: GitHubRelease = serde_json::from_slice(&latest)
            .map_err(|e| AgentError::Io(format!("Update check parse error: {e}")))?;
        let tag = release.tag_name;
        let current = parse_version(self.current).ok_or_else(|| {
            refused(format!(
                "this build's version {} is not plain",
                self.current
            ))
        })?;
        let newest = match parse_version(&tag) {
            Some(version) if !release.prerelease => version,
            _ => {
                return Err(refused(format!(
                    "{tag:?} is a prerelease or not a plain MAJOR.MINOR.PATCH release; \
                     install it with scripts/install.sh if you want it"
                )))
            }
        };
        if newest == current {
            return Ok(Err(format!(
                "Reformed Agent v{} is already the latest release ({tag}); nothing changed.",
                self.current
            )));
        }
        if newest < current {
            return Err(refused(format!(
                "{tag} is older than v{}; to downgrade, run scripts/install.sh {tag}",
                self.current
            )));
        }
        if newest[0] != current[0] {
            return Err(refused(format!(
                "{tag} is a new major version; read its release notes, then run scripts/install.sh {tag}"
            )));
        }
        Ok(Ok(tag))
    }
}

/// `v?MAJOR.MINOR.PATCH` with digits only and no leading zeros, so a tag is also a safe
/// URL path segment.
fn parse_version(text: &str) -> Option<[u64; 3]> {
    let mut parts = text.strip_prefix('v').unwrap_or(text).split('.');
    let mut next = || {
        parts
            .next()
            .filter(|part| part.bytes().all(|b| b.is_ascii_digit()))
            .filter(|part| *part == "0" || !part.starts_with('0'))?
            .parse::<u64>()
            .ok()
    };
    let version = [next()?, next()?, next()?];
    parts.next().is_none().then_some(version)
}

#[cfg(test)]
mod tests;
