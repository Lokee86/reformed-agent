//! `/backup snapshot restore`: the checks, then staging and moving the files in.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

/// Held, in `state-snapshots`, for the length of a restore.
const RESTORE_LOCK: &str = ".restore.lock";
/// Written in the staging folder once every file is staged, before the first move.
const MOVING: &str = "moving";

use super::{
    confined, copy_one, db_into, gateway_owns, gateway_refusal, new_dirs, printable, private_dir,
    private_file, read_manifest, snapshot_ids, state_entries, READ, RESTART, RESTORE_STAGING,
    SNAPSHOTS,
};

/// Restores every file a snapshot lists, or changes nothing. `id` must be one `list` shows, or
/// its number there. Every check runs first; then every file is staged (see [`stage`]), and only
/// when all are staged are they moved into the home, putting back what was moved if one fails.
pub(super) fn restore(home: &Path, id: &str) -> Result<String, String> {
    let root = confined(home, SNAPSHOTS)?;
    let ids = snapshot_ids(&root);
    let id = match id.parse::<usize>() {
        Ok(n) => ids.get(n.wrapping_sub(1)),
        Err(_) => ids.iter().find(|known| *known == id),
    }
    .ok_or_else(|| match id.parse::<usize>() {
        Ok(n) => format!("there is no snapshot number {n}"),
        Err(_) => format!("there is no snapshot '{id}'"),
    })?;
    // One restore per home at a time; the system drops the lock when the process ends.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(confined(&root, RESTORE_LOCK)?)
        .map_err(|e| format!("the restore lock could not be opened ({e})"))?;
    lock.try_lock()
        .map_err(|_| "another restore of this home is running; nothing was changed".to_string())?;
    let out = restore_locked(home, &root, id);
    // Released here rather than on close, as a process started meanwhile can share the file.
    let _ = lock.unlock();
    out
}

/// [`restore`] once the id is known and the lock is held.
fn restore_locked(home: &Path, root: &Path, id: &str) -> Result<String, String> {
    if gateway_owns(home) {
        return Err(gateway_refusal(cfg!(unix)));
    }
    let snapshot = confined(root, id)?;
    let manifest = read_manifest(&snapshot)?;
    if manifest.files.is_empty() {
        return Err(format!("snapshot {} lists no files", printable(id)));
    }
    let entries = state_entries();
    let mut plan = Vec::new();
    let mut seen = HashMap::new();
    for key in manifest.files.keys() {
        let (src, dst) = (confined(&snapshot, key)?, confined(home, key)?);
        let shown = printable(key);
        // The join keeps only the names, so `cron//j.json` is `cron/j.json`: use that form, and
        // refuse 2 keys for one file (on Windows and macOS disks names usually ignore case).
        let rel = Path::new(key)
            .iter()
            .map(|c| c.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let folded = dst.to_string_lossy().into_owned();
        #[cfg(any(windows, target_os = "macos"))]
        let folded = folded.to_lowercase();
        if let Some(first) = seen.insert(folded, key) {
            return Err(format!(
                "'{}' and '{shown}' name the same file",
                printable(first)
            ));
        }
        let under = |entry: &String| {
            rel.strip_prefix(entry.as_str())
                .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
        };
        if !entries.iter().any(under) {
            return Err(format!("'{shown}' is not a state file a snapshot holds"));
        }
        if !src.is_file() || fs::symlink_metadata(&dst).is_ok_and(|m| !m.is_file()) {
            return Err(format!(
                "'{shown}' is missing from the snapshot or is not a file in the home"
            ));
        }
        // `join_confined` refused links, so `is_file` sees the home's own entries.
        let mut parents = dst.ancestors().skip(1).take_while(|dir| *dir != home);
        if parents.any(Path::is_file) {
            return Err(format!(
                "'{shown}' needs a folder where the home has a file"
            ));
        }
        let db = rel.ends_with(".db");
        if db {
            sound_db(&src)
                .map_err(|e| format!("'{shown}' in the snapshot is not a sound database ({e})"))?;
        }
        plan.push((rel, src, dst, db));
    }
    // Databases go last: putting one back is the move most likely to fail.
    plan.sort_by_key(|item| item.3);
    put_back_all(&plan, &confined(root, RESTORE_STAGING)?)?;
    Ok(format!(
        "Restored {} files from snapshot {}.\n{RESTART}",
        plan.len(),
        printable(id)
    ))
}

/// `Ok` when SQLite's quick check passes on the database at `path`, else what it found.
fn sound_db(path: &Path) -> Result<(), String> {
    let verdict = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|db| db.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0)))
        .map_err(|e| e.to_string())?;
    (verdict == "ok").then_some(()).ok_or(verdict)
}

/// One file a restore puts back: its manifest path, its snapshot copy, its home path and whether
/// it is a database.
type Item = (String, PathBuf, PathBuf, bool);

/// Stages `plan` in `staging`, then moves it into the home. A failure while staging changes
/// nothing in the home; a failure while moving puts back what was already moved from the copies
/// kept in `staging/old/`. Only when that too fails does the staging folder stay, and the error
/// names the files left restored; later restores then refuse until the user removes it.
fn put_back_all(plan: &[Item], staging: &Path) -> Result<(), String> {
    // A restore that was killed or could not undo itself leaves this folder. Without the marker
    // it stopped whilst staging, so `old/` holds only copies of live databases and the folder
    // goes; with it, `old/` may hold the only copy of a replaced file.
    let moving = fs::symlink_metadata(staging.join(MOVING));
    let began = !matches!(moving, Err(e) if e.kind() == io::ErrorKind::NotFound);
    if began && holds_files(&staging.join("old")) {
        return Err(format!(
            "an earlier restore did not finish, and {} may hold the only copies of files it \
             replaced. Put back any you need, delete {}, then restore again; nothing in the home \
             was changed",
            staging.join("old").display(),
            staging.display()
        ));
    }
    let _ = fs::remove_dir_all(staging);
    if let Err(e) = stage(plan, staging) {
        let _ = fs::remove_dir_all(staging);
        return Err(format!("{e}; nothing in the home was changed"));
    }
    let mut made = Vec::new();
    for (n, item) in plan.iter().enumerate() {
        match move_one(item, staging) {
            Ok(dir) => made.push(dir),
            Err((e, undo)) => {
                let stuck: Vec<_> = plan[..n]
                    .iter()
                    .zip(&made)
                    .rev()
                    .filter(|(item, dir)| undo_one(item, staging, dir.as_deref()).is_err())
                    .map(|(item, _)| printable(&item.0))
                    .collect();
                let rel = printable(&item.0);
                let held = staging.join("old");
                let head = match undo {
                    None if stuck.is_empty() => {
                        let _ = fs::remove_dir_all(staging);
                        return Err(format!(
                            "'{rel}' could not be restored ({e}); the {n} files moved before it \
                             were put back, so nothing in the home was changed"
                        ));
                    }
                    None => format!("'{rel}' could not be restored ({e})"),
                    Some(u) if held.join(&item.0).exists() => format!(
                        "'{rel}' could not be restored ({e}) or put back ({u}), so the home has none"
                    ),
                    Some(u) => format!(
                        "'{rel}' could not be restored ({e}) or removed again ({u}), so the home \
                         has one it did not have"
                    ),
                };
                let tail = match stuck.is_empty() {
                    true => String::new(),
                    false => format!(
                        ", and these restored files could not be put back: {}",
                        stuck.join(", ")
                    ),
                };
                return Err(format!(
                    "{head}{tail}. The home's earlier copies are kept in {}; delete {} once \
                     nothing in it is needed, as restores refuse until then.",
                    held.display(),
                    staging.display()
                ));
            }
        }
    }
    let _ = fs::remove_dir_all(staging);
    Ok(())
}

/// Whether `dir` holds anything but folders; a folder that cannot be read counts as holding files.
fn holds_files(dir: &Path) -> bool {
    match fs::read_dir(dir) {
        Err(e) => e.kind() != io::ErrorKind::NotFound,
        Ok(entries) => entries
            .flatten()
            .any(|e| !e.file_type().is_ok_and(|t| t.is_dir()) || holds_files(&e.path())),
    }
}

/// Copies each snapshot file to `staging/new/<rel>`, owner-only, and each live database it
/// replaces to `staging/old/<rel>`, so every copy that can fail runs before the home changes;
/// then writes the [`MOVING`] marker, which tells a later restore that the home may have changed.
fn stage(plan: &[Item], staging: &Path) -> Result<(), String> {
    for (rel, src, dst, db) in plan {
        let (new, old) = (staging.join("new").join(rel), staging.join("old").join(rel));
        fault("stage", rel)
            .and_then(|()| private_dir(old.parent().unwrap_or(&old)))
            .and_then(|()| match db {
                true => copy_one(src, &new, true).map(drop),
                false => private_dir(new.parent().unwrap_or(&new)).and_then(|()| {
                    hermes_config::atomic_write_owner_only(&new, &fs::read(src)?)
                        .map_err(|e| io::Error::other(e.to_string()))
                }),
            })
            .and_then(|()| match *db && dst.exists() {
                true => copy_one(dst, &old, true).map(drop),
                false => Ok(()),
            })
            .map_err(|e| format!("'{}' could not be staged ({e})", printable(rel)))?;
    }
    fault("stage", MOVING)
        .and_then(|()| File::create(staging.join(MOVING))?.sync_all())
        .map_err(|e| format!("the restore could not begin ({e})"))
}

/// Moves one staged file into the home: a plain file by rename, after moving the home's copy to
/// `staging/old/`; a database through SQLite's backup API into the live file, which on Unix is
/// opened without following a link and, when new, is created owner-only. Returns the highest
/// folder it had to create. On failure it undoes its own change and returns both errors, the
/// second only when that undo failed too.
fn move_one(
    (rel, _, dst, db): &Item,
    staging: &Path,
) -> Result<Option<PathBuf>, (io::Error, Option<io::Error>)> {
    let (new, old) = (staging.join("new").join(rel), staging.join("old").join(rel));
    // Only another key the disk treats as this name (case or Unicode forms) has put a file here;
    // moving this one aside would overwrite that key's kept original.
    if !*db && fs::symlink_metadata(&old).is_ok() {
        let e = "another manifest path names the same file";
        return Err((io::Error::new(io::ErrorKind::AlreadyExists, e), None));
    }
    let made = dst
        .ancestors()
        .skip(1)
        .take_while(|dir| !dir.exists())
        .last();
    let made = made.map(Path::to_path_buf);
    let existed = dst.exists();
    let moved = new_dirs(dst.parent().unwrap_or(dst))
        .and_then(|()| match (db, existed) {
            (true, false) => private_file(dst).map(drop),
            (false, true) => fs::rename(dst, &old),
            _ => Ok(()),
        })
        .and_then(|()| fault("move", rel))
        .and_then(|()| match db {
            true => db_into(&new, READ, dst, live_flags()),
            false => fs::rename(&new, dst),
        });
    if let Err(e) = moved {
        // A failed backup step leaves the live database as it was; anything else goes back.
        let undone = fault("undo", rel).and_then(|()| match (db, existed) {
            (false, true) if old.exists() => fs::rename(&old, dst),
            (_, false) if dst.exists() => fs::remove_file(dst),
            _ => Ok(()),
        });
        remove_made(dst, made.as_deref());
        return Err((e, undone.err()));
    }
    Ok(made)
}

/// Puts back what [`move_one`] replaced: the home's earlier copy, or no file where there was none.
fn undo_one((rel, _, dst, db): &Item, staging: &Path, made: Option<&Path>) -> io::Result<()> {
    fault("undo", rel)?;
    let old = staging.join("old").join(rel);
    let undone = match (old.exists(), db) {
        (false, _) => fs::remove_file(dst),
        (true, false) => fs::rename(&old, dst),
        (true, true) => db_into(&old, READ, dst, live_flags()),
    };
    remove_made(dst, made);
    undone
}

/// How a live database is opened to be written: read-write and, on Unix, never through a link.
fn live_flags() -> OpenFlags {
    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW
}

/// Removes the empty folders from `dst`'s parent up to `top`, the highest one a move created.
fn remove_made(dst: &Path, top: Option<&Path>) {
    let Some(top) = top else { return };
    for dir in dst.ancestors().skip(1) {
        let _ = fs::remove_dir(dir);
        if dir == top {
            break;
        }
    }
}

#[cfg(test)]
thread_local! {
    /// `(step, file)` pairs a test makes fail: `stage`, `move` or `undo`.
    pub(super) static FAULTS: std::cell::RefCell<Vec<(&'static str, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Fails `step` for `rel` when a test asked for it; always `Ok` outside tests.
fn fault(step: &str, rel: &str) -> io::Result<()> {
    #[cfg(test)]
    if FAULTS.with_borrow(|faults| faults.iter().any(|(s, r)| *s == step && r == rel)) {
        return Err(io::Error::other("injected fault"));
    }
    let _ = (step, rel);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_whose_earlier_copy_is_already_kept_is_not_moved_aside() {
        let tmp = tempfile::tempdir().unwrap();
        let (dst, staging) = (tmp.path().join("home/cron/a.json"), tmp.path().join("s"));
        // As after a first key moved `cron/A.json` aside on a disk that ignores case.
        for (path, text) in [
            (&dst, "restored A"),
            (&staging.join("old/cron/a.json"), "original"),
            (&staging.join("new/cron/a.json"), "restored a"),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let item = (
            "cron/a.json".to_string(),
            PathBuf::new(),
            dst.clone(),
            false,
        );
        let (e, undo) = move_one(&item, &staging).unwrap_err();
        assert_eq!(e.to_string(), "another manifest path names the same file");
        assert!(undo.is_none());
        let kept = fs::read_to_string(staging.join("old/cron/a.json")).unwrap();
        assert_eq!(kept, "original");
        assert_eq!(fs::read_to_string(&dst).unwrap(), "restored A");
    }
}
