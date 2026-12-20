//! Putting a verified binary in place: the update lock, extraction straight into the
//! staging file, the start-up check, the rollback link and the atomic rename.

use std::ffi::OsStr;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use hermes_core::AgentError;

use super::verify::run;
use super::{refused, MAX_ARCHIVE_BYTES, PACKAGED_NAME};

/// Homebrew keeps binaries under a `Cellar` folder (`/home/linuxbrew` on Linux); Nix and
/// Guix in their stores; MacPorts under `/opt/local`; `cargo install` in `~/.cargo/bin`;
/// distribution packages in the system folders. `/usr/local/bin`, where `install.sh` puts
/// root installs, is not a package manager's.
pub(super) fn package_manager(exe: &Path) -> Option<&'static str> {
    let under = |dirs: &[&str]| dirs.iter().any(|dir| exe.starts_with(dir));
    if exe.components().any(|part| part.as_os_str() == "Cellar") || under(&["/home/linuxbrew"]) {
        Some("Homebrew (run `brew upgrade`)")
    } else if under(&["/nix/store"]) {
        Some("Nix")
    } else if under(&["/gnu/store"]) {
        Some("Guix")
    } else if under(&["/opt/local"]) {
        Some("MacPorts")
    } else if exe.parent().is_some_and(|dir| dir.ends_with(".cargo/bin")) {
        Some("cargo (run `cargo install` again)")
    } else if under(&[
        "/usr/bin",
        "/usr/sbin",
        "/usr/lib",
        "/usr/libexec",
        "/bin",
        "/sbin",
        "/snap",
        "/var/lib/snapd",
    ]) {
        Some("the system package manager")
    } else {
        None
    }
}

/// Removes the lock file when the update ends, however it ends short of a kill.
pub(super) struct Lock(PathBuf);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Creates `.hermes-update.lock` beside the binary, or refuses: another update holds it,
/// or the folder cannot be written. `create_new` never follows a link at that path.
pub(super) fn lock(dir: &Path) -> Result<Lock, AgentError> {
    let path = dir.join(".hermes-update.lock");
    match File::create_new(&path) {
        Ok(_) => Ok(Lock(path)),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Err(refused(format!(
            "another update is running ({} exists); if none is, delete that file and try again",
            path.display()
        ))),
        Err(e) => Err(refused(format!(
            "cannot write to {} ({e}); reinstall with scripts/install.sh --dir <folder you own>",
            dir.display()
        ))),
    }
}

/// Copies the archive's single regular file `hermes` into `out`; any other entry (path,
/// link, device, duplicate or oversized) refuses the whole archive.
pub(super) fn extract_binary(archive: &[u8], out: &mut File) -> Result<(), AgentError> {
    let damaged = |e: std::io::Error| refused(format!("the release archive is damaged: {e}"));
    let mut found = false;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in tar.entries().map_err(damaged)? {
        let mut entry = entry.map_err(damaged)?;
        let path = entry.path().map_err(damaged)?.into_owned();
        let expected = path
            .components()
            .eq([Component::Normal(OsStr::new(PACKAGED_NAME))]);
        if !expected
            || found
            || !entry.header().entry_type().is_file()
            || entry.size() > MAX_ARCHIVE_BYTES as u64
        {
            return Err(refused(format!(
                "the release archive holds an unexpected entry {path:?}; \
                 only one regular file named {PACKAGED_NAME} is allowed"
            )));
        }
        found = true;
        std::io::copy(&mut entry, out).map_err(damaged)?;
    }
    if found {
        Ok(())
    } else {
        Err(refused(format!(
            "the release archive has no {PACKAGED_NAME} binary"
        )))
    }
}

/// Runs `binary --version` and requires `version` as one of the words it prints.
async fn reports_version(binary: &Path, version: &str, limit: Duration) -> Result<(), String> {
    let mut command = tokio::process::Command::new(binary);
    command.arg("--version");
    let output = run(command, limit).await?;
    let printed = String::from_utf8_lossy(&output.stdout);
    if output.status.success() && printed.split_whitespace().any(|word| word == version) {
        Ok(())
    } else {
        Err(format!(
            "exited with {} and printed {:?}",
            output.status,
            printed.trim()
        ))
    }
}

fn unchanged(exe: &Path, what: impl std::fmt::Display) -> AgentError {
    refused(format!("{what}; {} is unchanged", exe.display()))
}

/// Puts the verified `archive`'s binary at `exe` and returns where the old one is kept.
/// Every refusal leaves `exe` as it was. The old binary is hard-linked to
/// `<exe>.previous` (replacing an earlier rollback copy) only once the new one has run.
pub(super) async fn replace(
    exe: &Path,
    archive: &[u8],
    (from, to): (&str, &str),
    limit: Duration,
    rename: fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<PathBuf, AgentError> {
    let previous = rollback_path(exe)?;
    // A process started from the old binary may reach this after another update has
    // replaced it; linking the new binary as the rollback copy would lose the old one.
    reports_version(exe, from, limit).await.map_err(|e| {
        let what = format!("is no longer the v{from} binary that is running (it {e})");
        unchanged(
            exe,
            format!(
                "{} {what}; another update may have replaced it",
                exe.display()
            ),
        )
    })?;
    let staged = stage(exe, archive)?;
    reports_version(&staged, to, limit)
        .await
        .map_err(|e| unchanged(exe, format!("the new binary {e}")))?;
    swap(exe, &staged, &previous, rename)?;
    Ok(previous)
}

/// `<exe>.previous`, refusing a symbolic link there.
fn rollback_path(exe: &Path) -> Result<PathBuf, AgentError> {
    let mut previous = exe.as_os_str().to_owned();
    previous.push(".previous");
    let previous = PathBuf::from(previous);
    if std::fs::symlink_metadata(&previous).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(unchanged(
            exe,
            format!(
                "{} is a symbolic link; remove it so the rollback copy can go there",
                previous.display()
            ),
        ));
    }
    Ok(previous)
}

/// Writes the new binary into a fresh file beside `exe`, with `exe`'s permissions less
/// any set-ID and group or world write bits, synced and closed so it can run.
fn stage(exe: &Path, archive: &[u8]) -> Result<tempfile::TempPath, AgentError> {
    let dir = exe.parent().unwrap_or(Path::new("."));
    let mut staging = tempfile::Builder::new()
        .prefix(".hermes-update-")
        .tempfile_in(dir)
        .map_err(|e| unchanged(exe, format!("cannot stage ({e})")))?;
    extract_binary(archive, staging.as_file_mut())?;
    let permissions = std::fs::metadata(exe)
        .map_err(|e| unchanged(exe, format!("cannot stage ({e})")))?
        .permissions();
    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::Permissions::from_mode(permissions.mode() & 0o755)
    };
    let file = staging.as_file();
    file.set_permissions(permissions)
        .and_then(|()| file.sync_all())
        .map_err(|e| unchanged(exe, format!("cannot stage ({e})")))?;
    // Closed before it runs: an executable still open for writing cannot start.
    Ok(staging.into_temp_path())
}

/// Links the old binary as `previous`, then renames `staged` over `exe`. A rollback copy
/// already at `previous` is put back if the rename fails.
fn swap(
    exe: &Path,
    staged: &Path,
    previous: &Path,
    rename: fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), AgentError> {
    let dir = exe.parent().unwrap_or(Path::new("."));
    let kept = tempfile::Builder::new()
        .prefix(".hermes-previous-")
        .make_in(dir, |link| std::fs::hard_link(exe, link))
        .map_err(|e| unchanged(exe, format!("could not keep a rollback copy ({e})")))?
        .into_temp_path();
    // An older rollback copy stays under another name until the new binary is in place.
    let older = tempfile::Builder::new()
        .prefix(".hermes-older-")
        .make_in(dir, |link| std::fs::hard_link(previous, link))
        .ok()
        .map(|link| link.into_temp_path());
    let temp = kept.to_path_buf();
    kept.persist(previous).map_err(|e| {
        let what = format!("could not keep a rollback copy at {}", previous.display());
        unchanged(exe, format!("{what} ({})", e.error))
    })?;
    // Renaming onto a link to the same file does nothing and leaves the temporary name.
    let _ = std::fs::remove_file(&temp);
    rename(staged, exe).map_err(|e| {
        if let Some(older) = older {
            let aside = older.to_path_buf();
            let _ = older.persist(previous);
            let _ = std::fs::remove_file(&aside);
        }
        let what = format!("could not move the new binary into place ({e})");
        unchanged(exe, what)
    })?;
    // Makes the rename durable; a failure here changes nothing already done.
    let _ = File::open(dir).and_then(|folder| folder.sync_all());
    Ok(())
}

/// Notes `hermes` and `hermes-ultra` beside `exe` that are separate files rather than
/// links to it, since those keep their old version.
pub(super) fn separate_commands(exe: &Path) -> String {
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let mut notes = String::new();
    for name in ["hermes", "hermes-ultra"] {
        let command = exe.with_file_name(name);
        if std::fs::canonicalize(&command).is_ok_and(|target| target != exe) {
            notes.push_str(&format!(
                "\n{} is a separate file and was not updated.",
                command.display()
            ));
        }
    }
    notes
}
