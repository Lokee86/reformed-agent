//! Skill usage sidecar and curator provenance filters.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::skill::SkillError;
use crate::store::{read_regular_file_bounded_no_follow, MAX_SKILL_META_BYTES};

#[cfg(test)]
mod security_tests;

pub const STATE_ACTIVE: &str = "active";
pub const STATE_STALE: &str = "stale";
pub const STATE_ARCHIVED: &str = "archived";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillUsageRecord {
    #[serde(default)]
    pub use_count: u64,
    #[serde(default)]
    pub view_count: u64,
    #[serde(default)]
    pub patch_count: u64,
    #[serde(default = "default_state")]
    pub state: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived_at: Option<String>,
    #[serde(default)]
    pub last_used_at: Option<String>,
    #[serde(default)]
    pub last_viewed_at: Option<String>,
    #[serde(default)]
    pub last_patched_at: Option<String>,
    #[serde(default)]
    pub agent_created: bool,
}

impl Default for SkillUsageRecord {
    fn default() -> Self {
        Self {
            use_count: 0,
            view_count: 0,
            patch_count: 0,
            state: STATE_ACTIVE.to_string(),
            pinned: false,
            archived_at: None,
            last_used_at: None,
            last_viewed_at: None,
            last_patched_at: None,
            agent_created: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillUsageReportRow {
    pub name: String,
    pub use_count: u64,
    pub view_count: u64,
    pub patch_count: u64,
    pub activity_count: u64,
    pub state: String,
    pub pinned: bool,
    pub archived_at: Option<String>,
    pub last_activity_at: Option<String>,
}

fn default_state() -> String {
    STATE_ACTIVE.to_string()
}

fn now_iso() -> String {
    hermes_core::time::now_rfc3339()
}

pub fn usage_file(skills_dir: &Path) -> PathBuf {
    skills_dir.join(".usage.json")
}

fn usage_lock_file(skills_dir: &Path) -> PathBuf {
    skills_dir.join(".usage.lock")
}

struct UsageLock {
    path: PathBuf,
}

impl Drop for UsageLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_usage_lock(skills_dir: &Path) -> Result<UsageLock, SkillError> {
    acquire_usage_lock_with_timeout(skills_dir, Duration::from_secs(20))
}

fn acquire_usage_lock_with_timeout(
    skills_dir: &Path,
    timeout: Duration,
) -> Result<UsageLock, SkillError> {
    fs::create_dir_all(skills_dir)?;
    let path = usage_lock_file(skills_dir);
    let start = Instant::now();
    loop {
        match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
        {
            Ok(mut file) => {
                let _ = writeln!(file, "pid={}", std::process::id());
                return Ok(UsageLock { path });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if start.elapsed() > timeout {
                    return Err(SkillError::Io(format!(
                        "Timed out waiting for usage sidecar lock: {}",
                        path.display()
                    )));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

fn missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// The usage sidecar's real path, `None` when it is missing: `.usage.json`,
/// or the target of a link that stays inside the skills folder. A link that
/// leaves the folder, or dangles, is an error.
fn usage_target(skills_dir: &Path) -> Result<Option<PathBuf>, SkillError> {
    let path = usage_file(skills_dir);
    if missing(&path) {
        return Ok(None);
    }
    let real = fs::canonicalize(&path)?;
    if !real.starts_with(fs::canonicalize(skills_dir)?) {
        return Err(SkillError::GuardViolation(format!(
            "usage sidecar links outside the skills folder: {}",
            path.display()
        )));
    }
    Ok(Some(real))
}

/// Only a missing sidecar reads as empty. One that exists but cannot be read
/// or parsed is an error, so an update cannot overwrite its records.
fn read_usage(skills_dir: &Path) -> Result<BTreeMap<String, SkillUsageRecord>, SkillError> {
    let Some(path) = usage_target(skills_dir)? else {
        return Ok(BTreeMap::new());
    };
    let raw = read_regular_file_bounded_no_follow(&path, MAX_SKILL_META_BYTES)?;
    serde_json::from_str(&raw)
        .map_err(|e| SkillError::Parse(format!("Failed to parse usage sidecar: {e}")))
}

pub fn load_usage(skills_dir: &Path) -> BTreeMap<String, SkillUsageRecord> {
    read_usage(skills_dir).unwrap_or_default()
}

pub fn save_usage(
    skills_dir: &Path,
    usage: &BTreeMap<String, SkillUsageRecord>,
) -> Result<(), SkillError> {
    fs::create_dir_all(skills_dir)?;
    let body = encode_usage(usage)?;
    write_usage(skills_dir, &body)
}

fn encode_usage(usage: &BTreeMap<String, SkillUsageRecord>) -> Result<String, SkillError> {
    let body = serde_json::to_string_pretty(usage)
        .map_err(|e| SkillError::Parse(format!("Failed to encode usage sidecar: {e}")))?;
    if body.len() > MAX_SKILL_META_BYTES {
        return Err(SkillError::GuardViolation(
            "Usage sidecar exceeds the 1 MiB read limit".into(),
        ));
    }
    Ok(body)
}

fn write_usage(skills_dir: &Path, body: &str) -> Result<(), SkillError> {
    let path = usage_target(skills_dir)?.unwrap_or_else(|| usage_file(skills_dir));
    hermes_config::atomic_write_bytes_no_follow(&path, body.as_bytes(), None)
        .map_err(|e| SkillError::Io(e.to_string()))
}

fn mutate_usage<F>(skills_dir: &Path, skill_name: &str, mut f: F) -> Result<(), SkillError>
where
    F: FnMut(&mut SkillUsageRecord),
{
    let name = skill_name.trim();
    if name.is_empty() || is_protected_skill(skills_dir, name) {
        return Ok(());
    }
    let _lock = acquire_usage_lock(skills_dir)?;
    let mut usage = read_usage(skills_dir)?;
    let rec = usage.entry(name.to_string()).or_default();
    f(rec);
    save_usage(skills_dir, &usage)
}

pub fn get_record(skills_dir: &Path, skill_name: &str) -> SkillUsageRecord {
    load_usage(skills_dir)
        .get(skill_name)
        .cloned()
        .unwrap_or_default()
}

pub fn bump_view(skills_dir: &Path, skill_name: &str) -> Result<(), SkillError> {
    mutate_usage(skills_dir, skill_name, |rec| {
        rec.view_count += 1;
        rec.last_viewed_at = Some(now_iso());
    })
}

pub fn bump_use(skills_dir: &Path, skill_name: &str) -> Result<(), SkillError> {
    mutate_usage(skills_dir, skill_name, |rec| {
        rec.use_count += 1;
        rec.last_used_at = Some(now_iso());
    })
}

pub fn bump_patch(skills_dir: &Path, skill_name: &str) -> Result<(), SkillError> {
    mutate_usage(skills_dir, skill_name, |rec| {
        rec.patch_count += 1;
        rec.last_patched_at = Some(now_iso());
    })
}

pub fn mark_agent_created(skills_dir: &Path, skill_name: &str) -> Result<(), SkillError> {
    mutate_usage(skills_dir, skill_name, |rec| {
        rec.agent_created = true;
    })
}

pub fn set_state(skills_dir: &Path, skill_name: &str, state: &str) -> Result<(), SkillError> {
    if !matches!(state, STATE_ACTIVE | STATE_STALE | STATE_ARCHIVED) {
        return Ok(());
    }
    mutate_usage(skills_dir, skill_name, |rec| update_state(rec, state))
}

fn update_state(rec: &mut SkillUsageRecord, state: &str) {
    rec.state = state.to_string();
    rec.archived_at = (state == STATE_ARCHIVED).then(now_iso);
}

fn move_skill(
    skills_dir: &Path,
    name: &str,
    src: &Path,
    dest: &Path,
    state: &str,
) -> Result<(), SkillError> {
    let _lock = acquire_usage_lock(skills_dir)?;
    let mut usage = read_usage(skills_dir)?;
    update_state(usage.entry(name.to_string()).or_default(), state);
    let body = encode_usage(&usage)?;
    fs::rename(src, dest)?;
    if let Err(err) = write_usage(skills_dir, &body) {
        fs::rename(dest, src)?;
        return Err(err);
    }
    Ok(())
}

pub fn set_pinned(skills_dir: &Path, skill_name: &str, pinned: bool) -> Result<(), SkillError> {
    mutate_usage(skills_dir, skill_name, |rec| {
        rec.pinned = pinned;
    })
}

pub fn forget(skills_dir: &Path, skill_name: &str) -> Result<(), SkillError> {
    let name = skill_name.trim();
    if name.is_empty() {
        return Ok(());
    }
    let _lock = acquire_usage_lock(skills_dir)?;
    let mut usage = read_usage(skills_dir)?;
    usage.remove(name);
    save_usage(skills_dir, &usage)
}

pub(crate) fn read_skill_name_from_file(path: &Path, fallback: &str) -> String {
    let Ok(raw) = read_regular_file_bounded_no_follow(path, MAX_SKILL_META_BYTES) else {
        return fallback.to_string();
    };
    let trimmed = raw.trim_start();
    if !trimmed.starts_with("---") {
        return fallback.to_string();
    }
    let after_first = &trimmed[3..];
    let Some(end_idx) = after_first.find("\n---") else {
        return fallback.to_string();
    };
    let yaml = &after_first[..end_idx];
    let parsed = serde_yaml::from_str::<Value>(yaml).ok();
    parsed
        .as_ref()
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| fallback.to_string())
}

pub(crate) fn read_skill_name_from_dir(skill_dir: &Path) -> String {
    let fallback = skill_dir
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("skill");
    read_skill_name_from_file(&skill_dir.join("SKILL.md"), fallback)
}

/// A protection manifest's text, empty when it is missing. `None` when it
/// exists but cannot be read, which protects every skill.
fn read_manifest(path: &Path) -> Option<String> {
    if missing(path) {
        return Some(String::new());
    }
    read_regular_file_bounded_no_follow(path, MAX_SKILL_META_BYTES).ok()
}

fn bundled_skill_names(skills_dir: &Path) -> Option<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    let raw = read_manifest(&skills_dir.join(".bundled_manifest"))?;
    for line in raw.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let name = line.split_once(':').map(|(name, _)| name).unwrap_or(line);
        if !name.trim().is_empty() {
            names.insert(name.trim().to_string());
        }
    }
    Some(names)
}

#[derive(Debug, Deserialize)]
struct HubLock {
    #[serde(default)]
    installed: HubInstalledCollection,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum HubInstalledCollection {
    Vec(Vec<HubInstalledEntry>),
    Map(BTreeMap<String, HubInstalledEntry>),
}

impl Default for HubInstalledCollection {
    fn default() -> Self {
        Self::Vec(Vec::new())
    }
}

#[derive(Debug, Default, Deserialize)]
struct HubInstalledEntry {
    #[serde(default)]
    name: String,
    #[serde(default)]
    install_path: String,
    #[serde(flatten)]
    _rest: BTreeMap<String, Value>,
}

fn hub_installed_names(skills_dir: &Path) -> Option<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    if missing(skills_dir) {
        return Some(names);
    }
    let raw = read_manifest(&hermes_config::join_confined(skills_dir, ".hub/lock.json")?)?;
    let Ok(lock) = serde_json::from_str::<HubLock>(&raw) else {
        return Some(names);
    };
    let entries: Vec<(Option<String>, HubInstalledEntry)> = match lock.installed {
        HubInstalledCollection::Vec(entries) => {
            entries.into_iter().map(|entry| (None, entry)).collect()
        }
        HubInstalledCollection::Map(entries) => entries
            .into_iter()
            .map(|(name, entry)| (Some(name), entry))
            .collect(),
    };
    for (key, entry) in entries {
        if let Some(key) = key.filter(|v| !v.trim().is_empty()) {
            names.insert(key);
        }
        if !entry.name.trim().is_empty() {
            names.insert(entry.name.trim().to_string());
        }
        if !entry.install_path.trim().is_empty() {
            let install_path = entry.install_path.trim();
            let Some(skill_dir) = hub_skill_dir(skills_dir, install_path) else {
                continue;
            };
            if let Some(alias) = Path::new(install_path).file_name().and_then(|v| v.to_str()) {
                names.insert(alias.to_string());
            }
            if let Some(base) = skill_dir.file_name().and_then(|v| v.to_str()) {
                names.insert(base.to_string());
            }
            if skill_dir.join("SKILL.md").exists() {
                names.insert(read_skill_name_from_dir(&skill_dir));
            }
        }
    }
    Some(names)
}

fn hub_skill_dir(skills_dir: &Path, install_path: &str) -> Option<PathBuf> {
    if let Some(path) = hermes_config::join_confined(skills_dir, install_path) {
        return Some(path);
    }
    // A linked install is supported only when its resolved directory stays under the root.
    let relative = Path::new(install_path);
    if !relative
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return None;
    }
    let root = fs::canonicalize(skills_dir).ok()?;
    let real = fs::canonicalize(root.join(relative)).ok()?;
    let target = real.strip_prefix(&root).ok()?.to_str()?;
    hermes_config::join_confined(&root, target)
}

pub fn is_protected_skill(skills_dir: &Path, skill_name: &str) -> bool {
    let name = skill_name.trim();
    if name.is_empty() {
        return false;
    }
    let names_it = |names: BTreeSet<String>| names.contains(name);
    bundled_skill_names(skills_dir).is_none_or(names_it)
        || hub_installed_names(skills_dir).is_none_or(names_it)
}

pub fn is_agent_created(skills_dir: &Path, skill_name: &str) -> bool {
    !skill_name.trim().is_empty() && !is_protected_skill(skills_dir, skill_name)
}

fn find_skill_dir(skills_dir: &Path, skill_name: &str) -> Option<PathBuf> {
    let mut stack = vec![skills_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|v| v.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if !path.is_dir() {
                continue;
            }
            if path.join("SKILL.md").exists() {
                let declared = read_skill_name_from_dir(&path);
                if name == skill_name || declared == skill_name {
                    return Some(path);
                }
            } else {
                stack.push(path);
            }
        }
    }
    None
}

pub fn list_agent_created_skill_names(skills_dir: &Path) -> Vec<String> {
    let usage = load_usage(skills_dir);
    let mut names: Vec<String> = usage
        .iter()
        .filter_map(|(name, rec)| {
            if rec.agent_created && is_agent_created(skills_dir, name) {
                Some(name.clone())
            } else {
                None
            }
        })
        .collect();
    names.sort();
    names
}

pub fn agent_created_report(skills_dir: &Path) -> Vec<SkillUsageReportRow> {
    let usage = load_usage(skills_dir);
    let mut rows = Vec::new();
    for name in list_agent_created_skill_names(skills_dir) {
        let rec = usage.get(&name).cloned().unwrap_or_default();
        let last_activity_at = [
            rec.last_used_at.clone(),
            rec.last_viewed_at.clone(),
            rec.last_patched_at.clone(),
        ]
        .into_iter()
        .flatten()
        .max();
        rows.push(SkillUsageReportRow {
            name,
            use_count: rec.use_count,
            view_count: rec.view_count,
            patch_count: rec.patch_count,
            activity_count: rec.use_count + rec.view_count + rec.patch_count,
            state: rec.state,
            pinned: rec.pinned,
            archived_at: rec.archived_at,
            last_activity_at,
        });
    }
    rows
}

pub fn archive_skill(skills_dir: &Path, skill_name: &str) -> Result<(bool, String), SkillError> {
    let name = skill_name.trim();
    if name.is_empty() {
        return Ok((false, "Skill name is required.".to_string()));
    }
    if is_protected_skill(skills_dir, name) {
        return Ok((
            false,
            format!("Skill '{name}' is bundled or hub-installed and cannot be archived."),
        ));
    }
    let Some(src) = find_skill_dir(skills_dir, name) else {
        return Ok((false, format!("Skill '{name}' not found.")));
    };
    let archive_root = skills_dir.join(".archive");
    fs::create_dir_all(&archive_root)?;
    let mut dest = archive_root.join(name);
    if dest.exists() {
        dest = archive_root.join(format!(
            "{}-{}",
            name,
            jiff::Timestamp::now().strftime("%Y%m%d%H%M%S")
        ));
    }
    move_skill(skills_dir, name, &src, &dest, STATE_ARCHIVED)?;
    Ok((true, format!("Skill '{name}' archived.")))
}

fn find_archived_skill_dir(skills_dir: &Path, skill_name: &str) -> Option<PathBuf> {
    let archive_root = skills_dir.join(".archive");
    let mut stack = vec![archive_root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if path.join("SKILL.md").exists() {
                let dir_name = path.file_name().and_then(|v| v.to_str()).unwrap_or("");
                let declared = read_skill_name_from_dir(&path);
                if declared == skill_name
                    || dir_name == skill_name
                    || dir_name.starts_with(&format!("{skill_name}-"))
                {
                    return Some(path);
                }
            } else {
                stack.push(path);
            }
        }
    }
    None
}

pub fn restore_skill(skills_dir: &Path, skill_name: &str) -> Result<(bool, String), SkillError> {
    let name = skill_name.trim();
    if name.is_empty() {
        return Ok((false, "Skill name is required.".to_string()));
    }
    if is_protected_skill(skills_dir, name) || find_skill_dir(skills_dir, name).is_some() {
        return Ok((
            false,
            format!("Refusing to restore '{name}' because it would shadow an existing bundled, hub, or local skill."),
        ));
    }
    let Some(src) = find_archived_skill_dir(skills_dir, name) else {
        return Ok((false, format!("Archived skill '{name}' not found.")));
    };
    let dest = skills_dir.join(name);
    move_skill(skills_dir, name, &src, &dest, STATE_ACTIVE)?;
    Ok((true, format!("Skill '{name}' restored.")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_skill(skills_dir: &Path, name: &str, category: Option<&str>) -> PathBuf {
        let dir = category
            .map(|cat| skills_dir.join(cat).join(name))
            .unwrap_or_else(|| skills_dir.join(name));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: test\n---\n# body\n"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn save_load_and_missing_defaults() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        assert!(load_usage(skills).is_empty());
        let mut data = BTreeMap::new();
        data.insert(
            "skill-a".to_string(),
            SkillUsageRecord {
                use_count: 3,
                ..Default::default()
            },
        );
        save_usage(skills, &data).unwrap();
        assert_eq!(get_record(skills, "skill-a").use_count, 3);
        assert_eq!(get_record(skills, "missing").state, STATE_ACTIVE);
        assert!(!usage_file(skills)
            .parent()
            .unwrap()
            .join(".usage_")
            .exists());
    }

    #[test]
    fn bump_counters_and_forget() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        bump_view(skills, "x").unwrap();
        bump_use(skills, "x").unwrap();
        bump_patch(skills, "x").unwrap();
        let rec = get_record(skills, "x");
        assert_eq!(rec.view_count, 1);
        assert_eq!(rec.use_count, 1);
        assert_eq!(rec.patch_count, 1);
        assert!(rec.last_viewed_at.is_some());
        forget(skills, "x").unwrap();
        assert!(load_usage(skills).is_empty());
    }

    #[test]
    fn legacy_usage_preserves_counts_and_pin_across_state_changes() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        let path = usage_file(skills);
        let legacy = br#"{"draft-review":{"view_count":3}}"#;
        fs::write(&path, legacy).unwrap();

        let record = get_record(skills, "draft-review");
        assert_eq!(record.state, STATE_ACTIVE);
        assert_eq!(record.view_count, 3);
        assert!(!record.pinned);
        set_state(skills, "draft-review", "unknown").unwrap();
        forget(skills, " ").unwrap();
        assert_eq!(fs::read(&path).unwrap(), legacy);

        set_pinned(skills, "draft-review", true).unwrap();
        set_state(skills, "draft-review", STATE_ARCHIVED).unwrap();
        let archived = get_record(skills, "draft-review");
        assert_eq!(archived.state, STATE_ARCHIVED);
        assert!(archived.archived_at.is_some());
        assert!(archived.pinned);

        set_state(skills, "draft-review", STATE_STALE).unwrap();
        let stale = get_record(skills, "draft-review");
        assert_eq!(stale.state, STATE_STALE);
        assert_eq!(stale.view_count, 3);
        assert!(stale.pinned);
        assert_eq!(stale.archived_at, None);
    }

    #[test]
    fn skills_archive_reports_blank_and_missing_names_without_creating_state() {
        let dir = tempdir().unwrap();
        let skills = dir.path().join("skills");
        assert_eq!(
            archive_skill(&skills, " ").unwrap(),
            (false, "Skill name is required.".into())
        );
        assert_eq!(
            restore_skill(&skills, " ").unwrap(),
            (false, "Skill name is required.".into())
        );
        assert_eq!(
            archive_skill(&skills, "missing").unwrap(),
            (false, "Skill 'missing' not found.".into())
        );
        assert_eq!(
            restore_skill(&skills, "missing").unwrap(),
            (false, "Archived skill 'missing' not found.".into())
        );
        assert!(!skills.exists());
    }

    #[test]
    fn missing_archive_and_restore_targets_leave_other_skills_in_place() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        let active = write_skill(skills, "other-active", None);
        let archived = write_skill(skills, "other-archived", Some(".archive"));

        assert_eq!(
            archive_skill(skills, "missing").unwrap(),
            (false, "Skill 'missing' not found.".into())
        );
        assert_eq!(
            restore_skill(skills, "missing").unwrap(),
            (false, "Archived skill 'missing' not found.".into())
        );
        assert!(active.join("SKILL.md").is_file());
        assert!(archived.join("SKILL.md").is_file());
        assert!(!usage_file(skills).exists());
    }

    #[test]
    fn empty_legacy_hub_lock_does_not_protect_local_skills() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        fs::create_dir(skills.join(".hub")).unwrap();
        fs::write(skills.join(".hub/lock.json"), "{}").unwrap();
        let local = write_skill(skills, "draft-review", Some("writing"));
        assert!(!is_protected_skill(skills, " "));
        assert!(!is_protected_skill(skills, "draft-review"));
        assert!(archive_skill(skills, "draft-review").unwrap().0);
        assert!(!local.exists());
        assert!(restore_skill(skills, "draft-review").unwrap().0);
        assert!(skills.join("draft-review/SKILL.md").is_file());
    }

    #[test]
    fn legacy_hub_entry_without_install_path_protects_its_named_skill() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        let skill = write_skill(skills, "catalogue-notes", None);
        fs::create_dir(skills.join(".hub")).unwrap();
        fs::write(
            skills.join(".hub/lock.json"),
            r#"{"installed":[{"name":"catalogue-notes"}]}"#,
        )
        .unwrap();

        assert!(is_protected_skill(skills, "catalogue-notes"));
        assert!(!archive_skill(skills, "catalogue-notes").unwrap().0);
        assert!(skill.join("SKILL.md").is_file());
        assert!(!skills.join(".archive").exists());
    }

    #[test]
    fn corrupt_hub_metadata_leaves_local_and_bundled_skills_distinct() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        fs::create_dir_all(skills.join(".hub")).unwrap();
        let lock = skills.join(".hub/lock.json");
        let raw = "{broken metadata";
        fs::write(&lock, raw).unwrap();
        fs::write(skills.join(".bundled_manifest"), "garden:fixture\n").unwrap();

        assert!(is_protected_skill(skills, "garden"));
        assert!(!is_protected_skill(skills, "garden-log"));
        assert_eq!(fs::read_to_string(lock).unwrap(), raw);
    }

    #[test]
    fn protected_skills_do_not_get_usage_records() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        fs::create_dir_all(skills.join(".hub")).unwrap();
        fs::write(skills.join(".bundled_manifest"), "bundled:abc\n").unwrap();
        fs::write(
            skills.join(".hub").join("lock.json"),
            r#"{"installed":[{"name":"hubbed","install_path":"hubbed"}]}"#,
        )
        .unwrap();

        bump_view(skills, "bundled").unwrap();
        bump_use(skills, "hubbed").unwrap();
        set_state(skills, "bundled", STATE_ARCHIVED).unwrap();
        assert!(load_usage(skills).is_empty());
        assert!(!is_agent_created(skills, "bundled"));
        assert!(!is_agent_created(skills, "hubbed"));
        assert!(is_agent_created(skills, "mine"));
    }

    #[test]
    fn hub_lock_install_path_frontmatter_name_is_protected() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        let skill_dir = skills.join("productivity").join("getnote");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: get-note-display\n---\n# body\n",
        )
        .unwrap();
        fs::create_dir_all(skills.join(".hub")).unwrap();
        fs::write(
            skills.join(".hub").join("lock.json"),
            r#"{"installed":{"getnote":{"source":"taps/main","install_path":"productivity/getnote"}}}"#,
        )
        .unwrap();
        assert!(is_protected_skill(skills, "getnote"));
        assert!(is_protected_skill(skills, "get-note-display"));
    }

    #[test]
    fn agent_created_report_requires_marker_and_excludes_protected() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        write_skill(skills, "mine", None);
        write_skill(skills, "manual", None);
        mark_agent_created(skills, "mine").unwrap();
        bump_view(skills, "mine").unwrap();
        bump_view(skills, "manual").unwrap();

        let names = list_agent_created_skill_names(skills);
        assert_eq!(names, vec!["mine"]);
        let report = agent_created_report(skills);
        assert_eq!(report.len(), 1);
        assert_eq!(report[0].view_count, 1);
        assert_eq!(report[0].activity_count, 1);
    }

    #[test]
    fn archive_restore_and_collision_suffix() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        write_skill(skills, "dup", None);
        let (ok, _) = archive_skill(skills, "dup").unwrap();
        assert!(ok);
        write_skill(skills, "dup", None);
        let (ok, _) = archive_skill(skills, "dup").unwrap();
        assert!(ok);
        let archived = fs::read_dir(skills.join(".archive"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert!(archived.iter().any(|name| name == "dup"));
        assert!(archived.iter().any(|name| name.starts_with("dup-")));

        let (ok, _) = restore_skill(skills, "dup").unwrap();
        assert!(ok);
        assert!(skills.join("dup").join("SKILL.md").exists());
    }

    #[test]
    fn restore_finds_nested_archive_with_a_collision_suffix() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        let archive = skills.join(".archive");
        let archived = write_skill(&archive.join("notes"), "review-2026-11-29", None);
        let original = fs::read(archived.join("SKILL.md")).unwrap();
        fs::write(archive.join("README.txt"), "Archive notes").unwrap();
        set_state(skills, "review", STATE_ARCHIVED).unwrap();

        let (restored, message) = restore_skill(skills, "review").unwrap();
        assert!(restored, "{message}");
        assert_eq!(fs::read(skills.join("review/SKILL.md")).unwrap(), original);
        assert!(!archived.exists());
        assert_eq!(get_record(skills, "review").state, STATE_ACTIVE);
    }

    #[test]
    fn archive_ignores_hidden_skills_and_finds_a_nested_declared_name() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        let hidden = write_skill(skills, "garden-log", Some(".scratch"));
        fs::write(skills.join("README.md"), "# Garden skills").unwrap();
        assert!(!archive_skill(skills, "garden-log").unwrap().0);
        assert!(hidden.is_dir());

        let skill = write_skill(skills, "garden-log", Some("notes"));
        let renamed = skills.join("notes/plot-index");
        fs::rename(skill, &renamed).unwrap();
        let contents = fs::read(renamed.join("SKILL.md")).unwrap();
        assert!(archive_skill(skills, "garden-log").unwrap().0);
        assert!(!renamed.exists());
        assert_eq!(
            fs::read(skills.join(".archive/garden-log/SKILL.md")).unwrap(),
            contents
        );
        assert!(hidden.is_dir());
    }

    #[test]
    fn restore_preserves_existing_local_and_archived_skill_files() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        write_skill(skills, "garden-log", None);
        assert!(archive_skill(skills, "garden-log").unwrap().0);
        let archived = skills.join(".archive/garden-log/SKILL.md");
        let original = fs::read(&archived).unwrap();
        let local = write_skill(skills, "garden-log", None).join("SKILL.md");
        let edited = "---\nname: garden-log\n---\n# Updated notes\n";
        fs::write(&local, edited).unwrap();

        let (restored, message) = restore_skill(skills, "garden-log").unwrap();
        assert!(!restored);
        assert!(message.contains("shadow"), "{message}");
        assert_eq!(fs::read_to_string(&local).unwrap(), edited);
        assert_eq!(fs::read(&archived).unwrap(), original);
    }

    #[test]
    fn archive_refuses_protected_and_restore_refuses_shadowing() {
        let dir = tempdir().unwrap();
        let skills = dir.path();
        write_skill(skills, "shared", None);
        archive_skill(skills, "shared").unwrap();
        write_skill(skills, "shared", None);
        fs::write(skills.join(".bundled_manifest"), "shared:abc\n").unwrap();
        let (ok, msg) = restore_skill(skills, "shared").unwrap();
        assert!(!ok);
        assert!(msg.contains("shadow"));
        let (ok, _) = archive_skill(skills, "shared").unwrap();
        assert!(!ok);
    }

    #[test]
    fn usage_lock_retries_and_times_out() {
        let dir = tempdir().unwrap();
        let lock_path = usage_lock_file(dir.path());
        fs::write(&lock_path, "pid=99999\n").unwrap();

        let err = acquire_usage_lock_with_timeout(dir.path(), Duration::from_millis(20));
        assert!(matches!(err, Err(SkillError::Io(msg)) if msg.contains("Timed out")));
    }

    #[cfg(unix)]
    #[test]
    fn usage_lock_surfaces_non_exists_io_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let probe = dir.path().join(".write-probe");
        let write_blocked = fs::write(&probe, b"").is_err();
        let _ = fs::remove_file(&probe);
        let err = acquire_usage_lock_with_timeout(dir.path(), Duration::from_millis(5));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!write_blocked || err.is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn find_skill_dir_skips_non_utf8_entries() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(OsStr::from_bytes(b"bad\xffdir"))).unwrap();
        assert!(find_skill_dir(dir.path(), "missing").is_none());
    }
}
