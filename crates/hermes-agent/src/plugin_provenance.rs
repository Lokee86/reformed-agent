//! Provenance of plugin bundles: where each came from, the commit installed and
//! a fingerprint of its files. `hermes plugins install` records what it
//! installed and `hermes plugins record` pins what is on disk; `update` records
//! again only a plugin already recorded. `hermes plugins list` and `verify`,
//! and the discovery functions in `plugins.rs`, check each plugin.
//!
//! `update` never runs git in a plugin folder: it clones the recorded source
//! into a new folder and [`replace`]s the old one with it.
//!
//! The record is `<HERMES_HOME>/plugin-provenance.json`, keyed by the plugin
//! folder's path. Each recorded key is tested for existence, and `verify`
//! fingerprints, without running anything, a folder that is there but no
//! scanned plugins folder listed, unless it is another project's ([`account`]).
//! The one recorded string put to use is the source, which `update` gives to
//! git to clone.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

mod account;
mod advice;
mod files;
mod source;
pub use account::{account, Accounted};
pub use advice::{advice, shown};
#[cfg(test)]
use files::head_commit;
pub use files::{disable, fingerprint, plain_dir, plain_file, present, read_text};
pub use source::canonical_source;
use source::plain_absolute;

/// Record file name inside the Hermes home.
pub const RECORD_FILE: &str = "plugin-provenance.json";
/// Setting that makes discovery load only recorded plugins whose files match
/// the record, and nothing whilst the record cannot be read. Only the
/// environment Hermes starts with sets it: no `.env` file can.
pub const STRICT_ENV: &str = hermes_config::loader::REQUIRE_RECORDED_PLUGINS_ENV;
const RECORD_VERSION: u32 = 1;
/// What was recorded for one plugin folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvenanceEntry {
    pub name: String,
    /// Repository URL, or the absolute path of a plugin recorded in place.
    pub source: String,
    #[serde(default)]
    pub commit: Option<String>,
    /// The branch, tag or commit the plugin was installed at, when one was
    /// given; `update` leaves such a plugin alone. Records written before this
    /// field existed read as none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// Folder inside the source that holds the plugin; none for the root.
    #[serde(default)]
    pub subfolder: Option<String>,
    pub recorded_at: String,
    pub fingerprint: String,
    /// A plugin developed in place: edits keep it loading unless the strict
    /// setting is on.
    #[serde(default)]
    pub local: bool,
}

/// The whole record file.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvenanceRecord {
    pub version: u32,
    pub plugins: BTreeMap<String, ProvenanceEntry>,
}

/// The record as read; `Err` says why it cannot be used.
pub type LoadedRecord = Result<ProvenanceRecord, String>;

/// A plugin's provenance state at discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginState {
    Verified,
    Changed,
    Local,
    LocalEdited,
    Unrecorded,
    /// Recorded, but its folder is gone.
    Missing,
    RecordUnreadable(String),
}

impl PluginState {
    pub fn label(&self) -> &'static str {
        match self {
            PluginState::Verified => "verified",
            PluginState::Changed => "changed",
            PluginState::Local => "local",
            PluginState::LocalEdited => "local-edited",
            PluginState::Unrecorded => "unrecorded",
            PluginState::Missing => "missing",
            PluginState::RecordUnreadable(_) => "record-unreadable",
        }
    }

    /// Whether discovery may load a plugin in this state. With `strict` (the
    /// [`STRICT_ENV`] setting) only a recorded plugin whose files match loads.
    pub fn loads(&self, strict: bool) -> bool {
        match self {
            PluginState::Verified | PluginState::Local => true,
            PluginState::Changed | PluginState::Missing => false,
            _ => !strict,
        }
    }
}

/// A plugin's state with the entry it was checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provenance {
    pub state: PluginState,
    pub entry: Option<ProvenanceEntry>,
}

impl Provenance {
    /// One line for listings and warnings about the plugin called `name`.
    pub fn describe(&self, name: &str, folder: &Path) -> String {
        let origin = self.entry.as_ref().map_or(String::new(), |entry| {
            let commit = entry
                .commit
                .as_deref()
                .map_or(String::new(), |commit| format!(" @ {}", &commit[..8]));
            format!("; from {}{commit}", entry.source)
        });
        let label = self.state.label();
        let run = |verb: &str, flag: &str| advice(verb, flag, name, folder);
        match &self.state {
            PluginState::Changed => format!(
                "{label}{origin}; files differ from the record, not loaded; review them, then {}",
                run("record", "")
            ),
            PluginState::Missing => format!(
                "{label}{origin}; the recorded folder is gone; reinstall it, or {} to drop its record; that run removes no installed plugin",
                run("remove", "")
            ),
            PluginState::Unrecorded => {
                format!("{label}; not verified; {} to record it", run("record", ""))
            }
            PluginState::LocalEdited => format!(
                "{label}{origin}; files changed since they were recorded; review them, then {}, or reinstall the plugin",
                run("record", " --local")
            ),
            PluginState::RecordUnreadable(reason) => format!("{label} ({reason}); not verified"),
            _ => format!("{label}{origin}"),
        }
    }
}

/// Whether the [`STRICT_ENV`] setting is on.
pub fn strict() -> bool {
    strict_value(std::env::var_os(STRICT_ENV).as_deref())
}

/// Any value but empty, `0`, `false`, `no` or `off` (in any case) is on, so a
/// mistyped value errs towards refusing; so does one that is not text. A
/// warning names the variable and never shows its value.
fn strict_value(value: Option<&std::ffi::OsStr>) -> bool {
    let Some(value) = value else {
        return false;
    };
    let Some(text) = value.to_str() else {
        tracing::warn!("{STRICT_ENV} is set to something that is not text; treating it as on");
        return true;
    };
    match text.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "false" | "no" | "off" => false,
        "1" | "true" | "yes" | "on" => true,
        _ => {
            tracing::warn!("{STRICT_ENV} is not a word it knows (on or off); treating it as on");
            true
        }
    }
}

/// Path of the record file for a Hermes home.
pub fn record_path(hermes_dir: &Path) -> PathBuf {
    hermes_dir.join(RECORD_FILE)
}

/// Read and validate the record. A missing file is an empty record.
pub fn load(hermes_dir: &Path) -> LoadedRecord {
    let path = record_path(hermes_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ProvenanceRecord {
                version: RECORD_VERSION,
                plugins: BTreeMap::new(),
            })
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let record: ProvenanceRecord = serde_json::from_str(&text)
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))?;
    validate(&record).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(record)
}

/// Check one plugin folder, whose manifest calls it `name`, against the record.
pub fn check(record: &LoadedRecord, plugin_dir: &Path, name: &str) -> Provenance {
    let record = match record {
        Ok(record) => record,
        Err(reason) => {
            return Provenance {
                state: PluginState::RecordUnreadable(reason.clone()),
                entry: None,
            }
        }
    };
    let Some(entry) = entry_at(record, &key(plugin_dir)) else {
        // A recorded plugin moved to another folder beside it stays refused.
        let root = plugin_dir.parent().unwrap_or(plugin_dir);
        let moved = gone(record, root).find(|(_, entry)| entry.name.eq_ignore_ascii_case(name));
        return Provenance {
            state: if moved.is_some() {
                PluginState::Changed
            } else {
                PluginState::Unrecorded
            },
            entry: moved.map(|(_, entry)| entry.clone()),
        };
    };
    Provenance {
        state: checked(entry, plugin_dir),
        entry: Some(entry.clone()),
    }
}

/// Whether `plugin_dir`, whose manifest calls it `name`, has no record of its
/// own and is [`check`]ed `changed` against the record of a plugin of that
/// name whose folder beside it is gone.
pub fn held_by_missing(record: &LoadedRecord, plugin_dir: &Path, name: &str) -> bool {
    record
        .as_ref()
        .is_ok_and(|loaded| entry_at(loaded, &key(plugin_dir)).is_none())
        && check(record, plugin_dir, name).state == PluginState::Changed
}

/// The state of the files in `folder` against `entry`. Files that cannot be
/// read, and a link anywhere, count as changed.
pub fn checked(entry: &ProvenanceEntry, folder: &Path) -> PluginState {
    let matches = fingerprint(folder).is_ok_and(|found| found == entry.fingerprint);
    match (entry.local, matches) {
        (false, true) => PluginState::Verified,
        (false, false) => PluginState::Changed,
        (true, true) => PluginState::Local,
        (true, false) => PluginState::LocalEdited,
    }
}

/// Recorded plugins directly inside `root`, a folder that is there, whose
/// folder is gone.
fn gone<'a>(
    record: &'a ProvenanceRecord,
    root: &Path,
) -> impl Iterator<Item = (&'a String, &'a ProvenanceEntry)> + 'a {
    let root = std::fs::canonicalize(root)
        .ok()
        .map(|root| fold(&root.to_string_lossy()));
    record.plugins.iter().filter(move |(folder, _)| {
        let folder = Path::new(folder.as_str());
        root.as_ref().is_some_and(|root| {
            folder.parent().is_some_and(|parent| {
                Path::new(&fold(&parent.to_string_lossy())) == Path::new(root)
            })
        }) && !files::present(folder)
    })
}

/// Record a plugin folder's current files. `source` defaults to the folder's
/// absolute path and is stored in its [`canonical_source`] spelling. The record of a
/// plugin of the same name whose folder beside this one is gone is dropped:
/// this one replaces it.
pub fn record(
    hermes_dir: &Path,
    plugin_dir: &Path,
    name: &str,
    source: Option<&str>,
    commit: Option<&str>,
    git_ref: Option<&str>,
    local: bool,
) -> Result<ProvenanceEntry, String> {
    let source = source.map(canonical_source).transpose()?;
    let entry = ProvenanceEntry {
        name: name.to_string(),
        source: source.unwrap_or_else(|| lexical(plugin_dir).to_string_lossy().into_owned()),
        commit: commit.map(str::to_string),
        git_ref: git_ref.map(str::to_string),
        subfolder: None,
        recorded_at: jiff::Timestamp::now().to_string(),
        fingerprint: fingerprint(plugin_dir)
            .map_err(|error| format!("cannot fingerprint {}: {error}", plugin_dir.display()))?,
        local,
    };
    let root = plugin_dir.parent().unwrap_or(plugin_dir);
    change_record(hermes_dir, |record| {
        drop_gone(record, root, |_, gone| gone.name.eq_ignore_ascii_case(name));
        put(record, key(plugin_dir), entry.clone());
        true
    })?;
    Ok(entry)
}

/// Put the freshly cloned plugin `fresh` in place of the recorded plugin
/// folder `plugin_dir`, and record it with `recorded`'s name, source and kind
/// and with `commit`. A `.disabled` marker is carried over. The old folder is
/// moved to `<fresh>.old` first, for the caller to remove with `fresh`'s
/// folder. On an error the old folder and its record are as they were, unless
/// the error says the old folder could not be put back and where its copy is.
pub fn replace(
    hermes_dir: &Path,
    fresh: &Path,
    plugin_dir: &Path,
    recorded: &ProvenanceEntry,
    commit: Option<&str>,
) -> Result<ProvenanceEntry, String> {
    replace_with(
        &|from, to| std::fs::rename(from, to),
        hermes_dir,
        fresh,
        plugin_dir,
        recorded,
        commit,
    )
}

/// [`replace`] moving folders with `rename`.
fn replace_with(
    rename: &dyn Fn(&Path, &Path) -> io::Result<()>,
    hermes_dir: &Path,
    fresh: &Path,
    plugin_dir: &Path,
    recorded: &ProvenanceEntry,
    commit: Option<&str>,
) -> Result<ProvenanceEntry, String> {
    let entry = ProvenanceEntry {
        commit: commit.map(str::to_string),
        recorded_at: jiff::Timestamp::now().to_string(),
        fingerprint: fingerprint(fresh)
            .map_err(|error| format!("cannot fingerprint {}: {error}", fresh.display()))?,
        // The fresh tree is the repository's root, whatever the old one was.
        subfolder: None,
        ..recorded.clone()
    };
    // The marker is outside the fingerprint, so a disabled plugin stays
    // disabled. Whatever is there counts, a link included, and none is followed.
    if std::fs::symlink_metadata(plugin_dir.join(".disabled")).is_ok() {
        disable(fresh).map_err(|error| format!("cannot disable {}: {error}", fresh.display()))?;
    }
    let old = fresh.with_extension("old");
    let moved = |from: &Path, to: &Path| {
        rename(from, to).map_err(|error| {
            format!(
                "cannot move {} to {}: {error}",
                from.display(),
                to.display()
            )
        })
    };
    moved(plugin_dir, &old)?;
    // Whether the fresh tree is in place, so the way back starts by moving it out.
    let mut in_place = false;
    let placed = moved(fresh, plugin_dir).and_then(|()| {
        in_place = true;
        change_record(hermes_dir, |record| {
            put(record, key(plugin_dir), entry.clone());
            true
        })
    });
    if let Err(error) = placed {
        // Put the old folder back; its record was never changed.
        let back = if in_place {
            rename(plugin_dir, fresh)
        } else {
            Ok(())
        }
        .and_then(|()| rename(&old, plugin_dir));
        return Err(match back {
            Ok(()) => error,
            Err(why) => format!(
                "{error}; the old folder could not be put back ({why}); the old copy is in {}",
                old.display()
            ),
        });
    }
    Ok(entry)
}

/// Drop the record of each plugin whose recorded folder is gone and which is
/// called `name`, ignoring ASCII case, or whose folder is `folder`, wherever
/// it was recorded, so `remove` can clear every plugin [`account`] reports
/// missing. Only 'not found' shows a folder is gone: one that cannot be
/// probed for another reason keeps its record. Returns how many were dropped
/// and how many were kept so.
pub fn forget(
    hermes_dir: &Path,
    name: &str,
    folder: Option<&Path>,
) -> Result<(usize, usize), String> {
    if !record_path(hermes_dir).exists() {
        return Ok((0, 0));
    }
    let folder = folder.map(key);
    let (mut dropped, mut kept) = (0, 0);
    change_record(hermes_dir, |record| {
        let before = record.plugins.len();
        record.plugins.retain(|key, entry| {
            let named = entry.name.eq_ignore_ascii_case(name)
                || folder.as_deref().is_some_and(|folder| same(key, folder));
            match std::fs::symlink_metadata(key) {
                Err(error) if named && error.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) if named => {
                    kept += 1;
                    true
                }
                _ => true,
            }
        });
        dropped = before - record.plugins.len();
        dropped > 0
    })?;
    Ok((dropped, kept))
}

/// Drop each recorded plugin whose folder directly inside `root` is gone and
/// for which `which` holds.
fn drop_gone(
    record: &mut ProvenanceRecord,
    root: &Path,
    which: impl Fn(&str, &ProvenanceEntry) -> bool,
) -> usize {
    let stale: Vec<String> = gone(record, root)
        .filter(|(folder, entry)| which(folder, entry))
        .map(|(folder, _)| folder.clone())
        .collect();
    for folder in &stale {
        record.plugins.remove(folder);
    }
    stale.len()
}

/// Under an exclusive lock: read the record, apply `change`, and when it
/// reports a change validate and write it atomically. A record that cannot be
/// read is never replaced.
fn change_record(
    hermes_dir: &Path,
    change: impl FnOnce(&mut ProvenanceRecord) -> bool,
) -> Result<(), String> {
    let path = record_path(hermes_dir);
    std::fs::create_dir_all(hermes_dir)
        .map_err(|error| format!("cannot create {}: {error}", hermes_dir.display()))?;
    let lock_path = path.with_extension("json.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|error| format!("cannot open {}: {error}", lock_path.display()))?;
    lock.lock()
        .map_err(|error| format!("cannot lock {}: {error}", lock_path.display()))?;
    let mut record = load(hermes_dir)
        .map_err(|error| format!("{error}; move the file aside to start a new record"))?;
    if !change(&mut record) {
        return Ok(());
    }
    validate(&record)?;
    let bytes = serde_json::to_vec_pretty(&record).expect("the record serialises");
    hermes_config::atomic_write_owner_only(&path, &bytes)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

/// Whether this process has not yet reported this state for this folder.
pub fn first_report(plugin_dir: &Path, state: &PluginState) -> bool {
    static REPORTED: LazyLock<Mutex<HashSet<(String, &'static str)>>> =
        LazyLock::new(Mutex::default);
    REPORTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((key(plugin_dir), state.label()))
}

/// `path` made absolute, with `.` and `..` resolved by name.
fn lexical(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_default();
    let mut normal = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                normal.pop();
            }
            other => normal.push(other),
        }
    }
    normal
}

/// Record key of a plugin folder: its parent resolved through links, so any
/// spelling of the Hermes home gives the same key, then the folder's own name
/// (the folder may itself be a link). The key is the path as spelt, so it can
/// be probed on any volume; keys are compared with [`same`].
fn key(plugin_dir: &Path) -> String {
    let path = lexical(plugin_dir);
    let resolved = path
        .parent()
        .zip(path.file_name())
        .and_then(|(parent, name)| Some(std::fs::canonicalize(parent).ok()?.join(name)));
    resolved.unwrap_or(path).to_string_lossy().into_owned()
}

/// Whether 2 keys name one folder: equal once case is folded where file
/// systems usually ignore it, so a rename by case keeps the entry.
fn same(a: &str, b: &str) -> bool {
    fold(a) == fold(b)
}

/// The entry whose key is the [`same`] as `key`.
fn entry_at<'a>(record: &'a ProvenanceRecord, key: &str) -> Option<&'a ProvenanceEntry> {
    record
        .plugins
        .iter()
        .find(|(folder, _)| same(folder, key))
        .map(|(_, entry)| entry)
}

/// Record `entry` under `key`, in place of any entry under the [`same`] key.
fn put(record: &mut ProvenanceRecord, key: String, entry: ProvenanceEntry) {
    record.plugins.retain(|folder, _| !same(folder, &key));
    record.plugins.insert(key, entry);
}

#[cfg(any(windows, target_os = "macos"))]
fn fold(text: &str) -> String {
    text.to_lowercase()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn fold(text: &str) -> String {
    text.to_string()
}

/// Whether `git_ref` is a plain branch, tag or commit name, such as `main`,
/// `v1.2` or `feature/x`. Anything Git reads as an option, a forced or
/// mapped refspec (`+`, `:`) or a revision expression (`~ ^ @{ ..`), with a
/// space, control character, `?`, `*`, `[` or backslash, is refused.
pub fn valid_ref(git_ref: &str) -> bool {
    !git_ref.is_empty()
        && !git_ref.starts_with(['-', '+'])
        && !git_ref.contains("..")
        && !git_ref.contains("@{")
        && !git_ref
            .chars()
            .any(|c| c.is_control() || c == ' ' || ":~^?*[\\".contains(c))
}

fn lower_hex(value: &str, lengths: &[usize]) -> bool {
    lengths.contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate(record: &ProvenanceRecord) -> Result<(), String> {
    if record.version != RECORD_VERSION {
        return Err(format!("unsupported record version {}", record.version));
    }
    for (folder, entry) in &record.plugins {
        let subfolder = entry.subfolder.as_deref().is_none_or(|subfolder| {
            !subfolder.is_empty()
                && Path::new(subfolder)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
        });
        let valid = plain_absolute(folder)
            && canonical_source(&entry.source).is_ok_and(|source| source == entry.source)
            && subfolder
            && entry
                .commit
                .as_deref()
                .is_none_or(|commit| lower_hex(commit, &[40, 64]))
            && entry.git_ref.as_deref().is_none_or(valid_ref)
            && lower_hex(&entry.fingerprint, &[64]);
        if !valid {
            return Err(format!("invalid entry for {folder}"));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "plugin_provenance_tests.rs"]
mod tests;
