//! Rust-native disk cleanup for ephemeral Hermes files.
//!
//! This mirrors the bundled `plugins/disk-cleanup` behavior without loading
//! Python runtime code. Scope is limited to `HERMES_HOME` and `/tmp/hermes-*`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use hermes_core::{tool_schema, JsonSchema, ToolError, ToolHandler, ToolSchema};
use indexmap::IndexMap;
use jiff::Timestamp;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::credential_guard::ProtectedPaths;

const STATE_DIR_NAME: &str = "disk-cleanup";
const TRACKED_FILE_NAME: &str = "tracked.json";
const LOG_FILE_NAME: &str = "cleanup.log";
const LARGE_FILE_BYTES: u64 = 500 * 1024 * 1024;

const TEST_PREFIXES: &[&str] = &["test_", "tmp_"];
const TEST_SUFFIXES: &[&str] = &[".test.py", ".test.js", ".test.ts", ".test.md"];
const PROTECTED_AUTO_TOP_LEVEL: &[&str] = &[
    "disk-cleanup",
    "logs",
    "memories",
    "sessions",
    "config.yaml",
    "skills",
    "plugins",
    ".env",
    "USER.md",
    "MEMORY.md",
    "SOUL.md",
    "auth.json",
    "hermes-agent",
];
const PROTECTED_EMPTY_TOP_LEVEL: &[&str] = &[
    "logs",
    "memories",
    "sessions",
    "cron",
    "cronjobs",
    "cache",
    "skills",
    "plugins",
    "disk-cleanup",
    "optional-skills",
    "hermes-agent",
    "backups",
    "profiles",
    ".worktrees",
];
const EMPTY_DIR_SWEEP_PRUNE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "venv",
    ".venv",
    "site-packages",
    "__pycache__",
];

pub const ALLOWED_CATEGORIES: &[&str] = &[
    "temp",
    "test",
    "research",
    "download",
    "chrome-profile",
    "cron-output",
    "other",
];

pub const HELP_TEXT: &str = "\
/disk-cleanup - ephemeral-file cleanup

Subcommands:
  status                     Per-category breakdown + top-10 largest
  dry-run                    Preview what quick/deep would delete
  quick                      Run safe cleanup now (no prompts)
  deep                       Run quick, then list items that need prompts
  track <path> <category>    Manually add a path to tracking
  forget <path>              Stop tracking a path (does not delete)

Categories: temp | test | research | download | chrome-profile | cron-output | other

All operations are scoped to HERMES_HOME and /tmp/hermes-*.
Test files are auto-tracked on write_file / terminal and auto-cleaned at session end.
";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrackedItem {
    pub path: String,
    pub timestamp: String,
    pub category: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct CleanupSummary {
    pub deleted: usize,
    pub empty_dirs: usize,
    pub freed: u64,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct StatusSummary {
    pub categories: HashMap<String, CategorySummary>,
    pub top10: Vec<TopTrackedItem>,
    pub total_tracked: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct CategorySummary {
    pub count: usize,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TopTrackedItem {
    pub path: String,
    pub size: u64,
    pub category: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct DeepSummary {
    pub quick: CleanupSummary,
    pub deep_deleted: usize,
    pub deep_freed: u64,
}

#[derive(Debug, Clone)]
pub struct DiskCleanup {
    hermes_home: PathBuf,
}

impl DiskCleanup {
    pub fn new(hermes_home: impl Into<PathBuf>) -> Self {
        Self {
            hermes_home: hermes_home.into(),
        }
    }

    pub fn from_env() -> Self {
        Self::new(hermes_config::hermes_home())
    }

    pub fn hermes_home(&self) -> &Path {
        &self.hermes_home
    }

    pub fn state_dir(&self) -> PathBuf {
        self.hermes_home.join(STATE_DIR_NAME)
    }

    pub fn tracked_file(&self) -> PathBuf {
        self.state_dir().join(TRACKED_FILE_NAME)
    }

    pub fn log_file(&self) -> PathBuf {
        self.state_dir().join(LOG_FILE_NAME)
    }

    pub fn is_safe_path(&self, path: &Path) -> bool {
        let Ok(abs) = normalized_path(path) else {
            return false;
        };
        let home = fs::canonicalize(&self.hermes_home).unwrap_or_else(|_| {
            absolute_path(&self.hermes_home).unwrap_or(self.hermes_home.clone())
        });
        abs.starts_with(&home) || is_tmp_hermes_path(&abs)
    }

    pub fn load_tracked(&self) -> Vec<TrackedItem> {
        let tracked_file = self.tracked_file();
        if let Some(parent) = tracked_file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if !tracked_file.exists() {
            return Vec::new();
        }

        match fs::read_to_string(&tracked_file)
            .ok()
            .and_then(|text| serde_json::from_str::<Vec<TrackedItem>>(&text).ok())
        {
            Some(items) => items,
            None => {
                let backup = backup_path(&tracked_file);
                if let Some(items) = fs::read_to_string(&backup)
                    .ok()
                    .and_then(|text| serde_json::from_str::<Vec<TrackedItem>>(&text).ok())
                {
                    self.audit_log("WARN: tracked.json corrupted - restored from .bak");
                    return items;
                }
                self.audit_log("WARN: tracked.json corrupted, no backup - starting fresh");
                Vec::new()
            }
        }
    }

    pub fn save_tracked(&self, tracked: &[TrackedItem]) -> Result<(), ToolError> {
        let tracked_file = self.tracked_file();
        fs::create_dir_all(tracked_file.parent().unwrap_or(&self.hermes_home)).map_err(io_error)?;
        let json = serde_json::to_string_pretty(tracked)
            .map_err(|e| ToolError::ExecutionFailed(format!("serialize tracked.json: {e}")))?;
        if tracked_file.exists() {
            fs::copy(&tracked_file, backup_path(&tracked_file)).map_err(io_error)?;
        }
        hermes_config::atomic_write_bytes(&tracked_file, format!("{json}\n").as_bytes())
            .map_err(|e| ToolError::ExecutionFailed(format!("write tracked.json: {e}")))
    }

    pub fn guess_category(&self, path: &Path) -> Option<&'static str> {
        if !self.is_safe_path(path) {
            return None;
        }

        let home = fs::canonicalize(&self.hermes_home).unwrap_or_else(|_| {
            absolute_path(&self.hermes_home).unwrap_or(self.hermes_home.clone())
        });
        let parts: Vec<String> = normalized_path(path)
            .ok()
            .and_then(|abs| abs.strip_prefix(&home).ok().map(Path::to_path_buf))
            .map(|rel| {
                rel.components()
                    .filter_map(|c| c.as_os_str().to_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let top = parts.first().map(String::as_str).unwrap_or("");
        if PROTECTED_AUTO_TOP_LEVEL.contains(&top) {
            return None;
        }
        if top == "cron" || top == "cronjobs" {
            return match parts.get(1).map(String::as_str) {
                Some("output") => Some("cron-output"),
                _ => None,
            };
        }
        if top == "cache" {
            return Some("temp");
        }

        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if TEST_PREFIXES.iter().any(|prefix| name.starts_with(prefix)) {
            return Some("test");
        }
        if TEST_SUFFIXES.iter().any(|suffix| name.ends_with(suffix)) {
            return Some("test");
        }
        None
    }

    pub fn track(&self, path: &Path, category: &str) -> Result<bool, ToolError> {
        let category = if ALLOWED_CATEGORIES.contains(&category) {
            category
        } else {
            self.audit_log(&format!(
                "WARN: unknown category '{category}', using 'other'"
            ));
            "other"
        };

        if !path.exists() {
            self.audit_log(&format!("SKIP: {} (does not exist)", path.display()));
            return Ok(false);
        }
        let path = fs::canonicalize(path).map_err(io_error)?;
        if !self.is_safe_path(&path) {
            self.audit_log(&format!("REJECT: {} (outside HERMES_HOME)", path.display()));
            return Ok(false);
        }
        if self.holds_credential_path(&path) {
            self.audit_log(&format!("REJECT: {} (credential path)", path.display()));
            return Ok(false);
        }

        let size = fs::metadata(&path)
            .map(|m| if m.is_file() { m.len() } else { 0 })
            .unwrap_or(0);
        let mut tracked = self.load_tracked();
        let path_str = path.to_string_lossy().to_string();
        if tracked.iter().any(|item| item.path == path_str) {
            return Ok(false);
        }
        tracked.push(TrackedItem {
            path: path_str.clone(),
            timestamp: hermes_core::time::now_rfc3339(),
            category: category.to_string(),
            size,
        });
        self.save_tracked(&tracked)?;
        self.audit_log(&format!(
            "TRACKED: {} ({category}, {})",
            path.display(),
            fmt_size(size)
        ));
        Ok(true)
    }

    pub fn forget(&self, path: &Path) -> Result<usize, ToolError> {
        let target = comparable_path(path);
        let mut tracked = self.load_tracked();
        let before = tracked.len();
        tracked.retain(|item| comparable_path(Path::new(&item.path)) != target);
        let removed = before.saturating_sub(tracked.len());
        if removed > 0 {
            self.save_tracked(&tracked)?;
            self.audit_log(&format!("FORGOT: {} ({removed} entries)", target.display()));
        }
        Ok(removed)
    }

    pub fn dry_run(&self) -> (Vec<TrackedItem>, Vec<TrackedItem>) {
        let now = Timestamp::now();
        let mut auto = Vec::new();
        let mut prompt = Vec::new();
        for item in self.load_tracked() {
            let path = Path::new(&item.path);
            if !path.exists() {
                continue;
            }
            if item.category == "cron-output" && self.guess_category(path) != Some("cron-output") {
                continue;
            }
            if self.is_protected_cron_path(path) {
                continue;
            }
            let age_days = age_days(&item.timestamp, now).unwrap_or(0);
            match item.category.as_str() {
                "test" => auto.push(item),
                "temp" if age_days > 7 => auto.push(item),
                "cron-output" if age_days > 14 => auto.push(item),
                "research" if age_days > 30 => prompt.push(item),
                "chrome-profile" if age_days > 14 => prompt.push(item),
                _ if item.size > LARGE_FILE_BYTES => prompt.push(item),
                _ => {}
            }
        }
        (auto, prompt)
    }

    pub fn quick(&self) -> CleanupSummary {
        let tracked = self.load_tracked();
        let now = Timestamp::now();
        let mut deleted = 0usize;
        let mut freed = 0u64;
        let mut new_tracked = Vec::new();
        let mut errors = Vec::new();
        let protected = self.protected_paths();

        for item in tracked {
            let path = Path::new(&item.path);
            if !path.exists() {
                self.audit_log(&format!(
                    "STALE: {} (removed from tracking)",
                    path.display()
                ));
                continue;
            }
            let age_days = age_days(&item.timestamp, now).unwrap_or(0);
            if item.category == "cron-output" && self.guess_category(path) != Some("cron-output") {
                self.audit_log(&format!("SKIP stale cron-output entry: {}", path.display()));
                continue;
            }
            if self.is_protected_cron_path(path) {
                self.audit_log(&format!("SKIP protected cron path: {}", path.display()));
                continue;
            }
            // The tracked list is a file a model can write, so judge each
            // entry again before deleting it.
            if !self.is_safe_path(path) || self.is_home(path) || self.is_credential_path(path) {
                self.audit_log(&format!("SKIP unsafe entry: {}", path.display()));
                continue;
            }
            let should_delete = item.category == "test"
                || (item.category == "temp" && age_days > 7)
                || (item.category == "cron-output" && age_days > 14);

            if should_delete {
                match self.remove_unguarded(path, &protected) {
                    Ok(()) => {
                        freed = freed.saturating_add(item.size);
                        deleted += 1;
                        self.audit_log(&format!(
                            "DELETED: {} ({}, {})",
                            path.display(),
                            item.category,
                            fmt_size(item.size)
                        ));
                    }
                    Err(err) => {
                        self.audit_log(&format!("ERROR deleting {}: {err}", path.display()));
                        errors.push(format!("{}: {err}", path.display()));
                        new_tracked.push(item);
                    }
                }
            } else {
                new_tracked.push(item);
            }
        }

        let empty_dirs = self.remove_empty_dirs();
        if let Err(err) = self.save_tracked(&new_tracked) {
            errors.push(err.to_string());
        }
        self.audit_log(&format!(
            "QUICK_SUMMARY: {deleted} files, {empty_dirs} dirs, {}",
            fmt_size(freed)
        ));

        CleanupSummary {
            deleted,
            empty_dirs,
            freed,
            errors,
        }
    }

    pub fn deep_without_confirm(&self) -> DeepSummary {
        DeepSummary {
            quick: self.quick(),
            deep_deleted: 0,
            deep_freed: 0,
        }
    }

    pub fn status(&self) -> StatusSummary {
        let tracked = self.load_tracked();
        let mut categories: HashMap<String, CategorySummary> = HashMap::new();
        let mut existing = Vec::new();

        for item in &tracked {
            let entry = categories.entry(item.category.clone()).or_default();
            entry.count += 1;
            entry.size = entry.size.saturating_add(item.size);
            if Path::new(&item.path).exists() {
                existing.push(TopTrackedItem {
                    path: item.path.clone(),
                    size: item.size,
                    category: item.category.clone(),
                });
            }
        }
        existing.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
        existing.truncate(10);

        StatusSummary {
            categories,
            top10: existing,
            total_tracked: tracked.len(),
        }
    }

    /// A path the file tools may not write, which cleanup may not delete.
    fn is_credential_path(&self, path: &Path) -> bool {
        crate::credential_guard::is_link_target_write_denied(path)
            || crate::credential_guard::is_write_denied_with_roots(
                path,
                dirs::home_dir().as_deref(),
                Some(&self.hermes_home),
            )
    }

    /// The paths cleanup keeps: those the file tools protect, and the stores
    /// of this cleaner's Hermes home.
    fn protected_paths(&self) -> ProtectedPaths {
        ProtectedPaths::current().and_hermes_home(&self.hermes_home)
    }

    /// The Hermes home itself, a credential path, or a folder holding one.
    fn holds_credential_path(&self, path: &Path) -> bool {
        self.is_home(path)
            || self.is_credential_path(path)
            || self.protected_paths().removed_by(path).is_some()
    }

    fn is_home(&self, path: &Path) -> bool {
        comparable_path(path) == comparable_path(&self.hermes_home)
    }

    /// Deletes `path`, leaving any protected path inside it (and the
    /// folders that hold one) in place, so a store that appears after
    /// tracking survives. Only folders that hold one are walked.
    fn remove_unguarded(&self, path: &Path, protected: &ProtectedPaths) -> io::Result<()> {
        if protected.contains(path) {
            return Ok(());
        }
        if !fs::symlink_metadata(path)?.is_dir() {
            return fs::remove_file(path);
        }
        if protected.removed_by(path).is_none() {
            return fs::remove_dir_all(path);
        }
        for entry in fs::read_dir(path)? {
            self.remove_unguarded(&entry?.path(), protected)?;
        }
        match fs::remove_dir(path) {
            Err(_) if fs::read_dir(path).is_ok_and(|mut rest| rest.next().is_some()) => Ok(()),
            result => result,
        }
    }

    fn is_protected_cron_path(&self, path: &Path) -> bool {
        let Ok(abs) = normalized_path(path) else {
            return false;
        };
        let home = fs::canonicalize(&self.hermes_home).unwrap_or_else(|_| {
            absolute_path(&self.hermes_home).unwrap_or(self.hermes_home.clone())
        });
        let Ok(rel) = abs.strip_prefix(&home) else {
            return false;
        };
        let parts: Vec<_> = rel
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect();

        matches!(
            parts.as_slice(),
            ["cron"]
                | ["cronjobs"]
                | ["cron", "jobs.json"]
                | ["cronjobs", "jobs.json"]
                | ["cron", ".tick.lock"]
                | ["cronjobs", ".tick.lock"]
        )
    }

    fn remove_empty_dirs(&self) -> usize {
        self.remove_empty_dirs_with_reader(|dir| fs::read_dir(dir))
    }

    fn remove_empty_dirs_with_reader(
        &self,
        read_dir: fn(&Path) -> std::io::Result<fs::ReadDir>,
    ) -> usize {
        let mut dirs = Vec::new();
        collect_pruned_dirs_postorder(&self.hermes_home, &self.hermes_home, &mut dirs);
        let mut removed = 0usize;
        for dir in dirs {
            if let Ok(mut entries) = read_dir(&dir) {
                if entries.next().is_some() {
                    continue;
                }
                if fs::remove_dir(&dir).is_ok() {
                    removed += 1;
                    self.audit_log(&format!("DELETED: {} (empty dir)", dir.display()));
                }
            }
        }
        removed
    }

    fn audit_log(&self, message: &str) {
        let log_file = self.log_file();
        if fs::create_dir_all(log_file.parent().unwrap_or(&self.hermes_home)).is_err() {
            return;
        }
        let timestamp = jiff::Timestamp::now().strftime("%Y-%m-%d %H:%M:%S");
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_file)
        {
            let _ = writeln!(file, "[{timestamp}] {message}");
        }
    }
}

pub fn fmt_size(mut n: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = n as f64;
    for unit in units {
        if n < 1024 {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.0;
        n /= 1024;
    }
    format!("{value:.1} PB")
}

pub fn format_status(status: &StatusSummary) -> String {
    let mut lines = vec![
        format!("{:<20} {:>6}  {:>10}", "Category", "Files", "Size"),
        "-".repeat(40),
    ];
    let mut categories: Vec<_> = status.categories.iter().collect();
    categories.sort_by(|(left_name, left), (right_name, right)| {
        right
            .size
            .cmp(&left.size)
            .then_with(|| left_name.cmp(right_name))
    });
    for (category, summary) in categories {
        lines.push(format!(
            "{category:<20} {:>6}  {:>10}",
            summary.count,
            fmt_size(summary.size)
        ));
    }
    if status.categories.is_empty() {
        lines.push("(nothing tracked yet)".to_string());
    }
    lines.push(String::new());
    lines.push("Top 10 largest tracked files:".to_string());
    if status.top10.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for (idx, item) in status.top10.iter().enumerate() {
            lines.push(format!(
                "  {:>2}. {:>8}  [{}]  {}",
                idx + 1,
                fmt_size(item.size),
                item.category,
                item.path
            ));
        }
    }
    lines.join("\n")
}

pub fn handle_slash_args(cleaner: &DiskCleanup, args: &[&str]) -> String {
    let subcommand = args.first().copied().unwrap_or("help");
    if matches!(subcommand, "help" | "-h" | "--help") {
        return HELP_TEXT.to_string();
    }

    match subcommand {
        "status" => format_status(&cleaner.status()),
        "dry-run" => {
            let (auto, prompt) = cleaner.dry_run();
            let auto_size: u64 = auto.iter().map(|item| item.size).sum();
            let prompt_size: u64 = prompt.iter().map(|item| item.size).sum();
            let mut lines = vec![
                "Dry-run preview (nothing deleted):".to_string(),
                format!(
                    "  Auto-delete : {} files ({})",
                    auto.len(),
                    fmt_size(auto_size)
                ),
            ];
            for item in &auto {
                lines.push(format!("    [{}] {}", item.category, item.path));
            }
            lines.push(format!(
                "  Needs prompt: {} files ({})",
                prompt.len(),
                fmt_size(prompt_size)
            ));
            for item in &prompt {
                lines.push(format!("    [{}] {}", item.category, item.path));
            }
            lines.push(format!(
                "\n  Total potential: {}",
                fmt_size(auto_size.saturating_add(prompt_size))
            ));
            lines.join("\n")
        }
        "quick" => format_cleanup_summary(&cleaner.quick()),
        "deep" => {
            let quick = cleaner.quick();
            let (_auto, prompt) = cleaner.dry_run();
            let mut lines = vec![format_cleanup_summary(&quick)];
            if !prompt.is_empty() {
                let size: u64 = prompt.iter().map(|item| item.size).sum();
                lines.push(format!(
                    "\n{} item(s) need confirmation ({}):",
                    prompt.len(),
                    fmt_size(size)
                ));
                for item in prompt {
                    lines.push(format!("  [{}] {}", item.category, item.path));
                }
                lines.push(
                    "\nRun `/disk-cleanup forget <path>` to skip, or delete manually via terminal."
                        .to_string(),
                );
            }
            lines.join("\n")
        }
        "track" => {
            if args.len() < 3 {
                return "Usage: /disk-cleanup track <path> <category>".to_string();
            }
            let category = args[2];
            if !ALLOWED_CATEGORIES.contains(&category) {
                return format!(
                    "Unknown category '{category}'. Allowed: {:?}",
                    ALLOWED_CATEGORIES
                );
            }
            match cleaner.track(Path::new(args[1]), category) {
                Ok(true) => format!("Tracked {} as '{category}'.", args[1]),
                Ok(false) => format!(
                    "Not tracked (already present, missing, or outside HERMES_HOME): {}",
                    args[1]
                ),
                Err(err) => format!("Failed to track {}: {err}", args[1]),
            }
        }
        "forget" => {
            if args.len() < 2 {
                return "Usage: /disk-cleanup forget <path>".to_string();
            }
            match cleaner.forget(Path::new(args[1])) {
                Ok(0) => format!("Not found in tracking: {}", args[1]),
                Ok(n) => format!(
                    "Removed {n} tracking entr{} for {}.",
                    if n == 1 { "y" } else { "ies" },
                    args[1]
                ),
                Err(err) => format!("Failed to forget {}: {err}", args[1]),
            }
        }
        _ => format!("Unknown subcommand: {subcommand}\n\n{HELP_TEXT}"),
    }
}

fn format_cleanup_summary(summary: &CleanupSummary) -> String {
    let mut base = format!(
        "[disk-cleanup] Cleaned {} files + {} empty dirs, freed {}.",
        summary.deleted,
        summary.empty_dirs,
        fmt_size(summary.freed)
    );
    if !summary.errors.is_empty() {
        base.push_str(&format!(
            "\n  {} error(s); see cleanup.log.",
            summary.errors.len()
        ));
    }
    base
}

#[derive(Debug, Clone)]
pub struct DiskCleanupAutoTracker {
    cleaner: DiskCleanup,
    recent_test_tracks: Arc<Mutex<HashSet<String>>>,
}

impl DiskCleanupAutoTracker {
    pub fn new(cleaner: DiskCleanup) -> Self {
        Self {
            cleaner,
            recent_test_tracks: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn post_tool_call_success(&self, tool_name: &str, params: &Value, output: &str) {
        for candidate in extract_candidate_paths(tool_name, params, output) {
            let path = expand_user(candidate);
            let Some(category) = self.cleaner.guess_category(&path) else {
                continue;
            };
            let Ok(true) = self.cleaner.track(&path, category) else {
                continue;
            };
            if category == "test" {
                if let Ok(mut tracked) = self.recent_test_tracks.lock() {
                    tracked.insert(comparable_path(&path).to_string_lossy().to_string());
                }
            }
        }
    }

    pub fn on_session_end(&self) -> Option<CleanupSummary> {
        let should_run = self
            .recent_test_tracks
            .lock()
            .map(|mut tracked| {
                let should_run = !tracked.is_empty();
                tracked.clear();
                should_run
            })
            .unwrap_or(false);
        if should_run {
            Some(self.cleaner.quick())
        } else {
            None
        }
    }
}

impl Default for DiskCleanupAutoTracker {
    fn default() -> Self {
        Self::new(DiskCleanup::from_env())
    }
}

pub struct DiskCleanupHandler {
    cleaner: DiskCleanup,
}

impl DiskCleanupHandler {
    pub fn new(cleaner: DiskCleanup) -> Self {
        Self { cleaner }
    }
}

impl Default for DiskCleanupHandler {
    fn default() -> Self {
        Self::new(DiskCleanup::from_env())
    }
}

#[async_trait]
impl ToolHandler for DiskCleanupHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".into()))?;

        match action {
            "status" => Ok(json!(self.cleaner.status()).to_string()),
            "dry_run" | "dry-run" => {
                let (auto, prompt) = self.cleaner.dry_run();
                Ok(json!({ "auto_delete": auto, "needs_prompt": prompt }).to_string())
            }
            "quick" => Ok(json!(self.cleaner.quick()).to_string()),
            "deep" => Ok(json!(self.cleaner.deep_without_confirm()).to_string()),
            "track" => {
                let path = params
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'path' parameter".into()))?;
                let category =
                    params
                        .get("category")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ToolError::InvalidParams("Missing 'category' parameter".into())
                        })?;
                if !ALLOWED_CATEGORIES.contains(&category) {
                    return Err(ToolError::InvalidParams(format!(
                        "Unknown category '{category}'. Allowed: {ALLOWED_CATEGORIES:?}"
                    )));
                }
                let tracked = self.cleaner.track(Path::new(path), category)?;
                Ok(json!({ "tracked": tracked, "path": path, "category": category }).to_string())
            }
            "forget" => {
                let path = params
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'path' parameter".into()))?;
                let removed = self.cleaner.forget(Path::new(path))?;
                Ok(json!({ "removed": removed, "path": path }).to_string())
            }
            other => Err(ToolError::InvalidParams(format!(
                "Unknown action: '{other}'. Use status, dry_run, quick, deep, track, or forget."
            ))),
        }
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "action".into(),
            json!({
                "type": "string",
                "description": "Disk cleanup action: status, dry_run, quick, deep, track, or forget",
                "enum": ["status", "dry_run", "quick", "deep", "track", "forget"]
            }),
        );
        props.insert(
            "path".into(),
            json!({
                "type": "string",
                "description": "Path for track/forget actions"
            }),
        );
        props.insert(
            "category".into(),
            json!({
                "type": "string",
                "description": "Tracking category for track action",
                "enum": ALLOWED_CATEGORIES
            }),
        );

        tool_schema(
            "disk_cleanup",
            "Track, inspect, and clean ephemeral Hermes files under HERMES_HOME or /tmp/hermes-*.",
            JsonSchema::object(props, vec!["action".into()]),
        )
    }
}

fn extract_candidate_paths(tool_name: &str, params: &Value, output: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    match tool_name {
        "write_file" | "patch" => {
            if let Some(path) = params.get("path").and_then(|v| v.as_str()) {
                candidates.push(path.to_string());
            }
        }
        "terminal" => {
            if let Some(command) = params.get("command").and_then(|v| v.as_str()) {
                candidates.extend(extract_absolute_like_paths(command));
            }
            if output.len() < 4096 {
                candidates.extend(extract_absolute_like_paths(output));
            }
        }
        _ => {}
    }
    candidates.sort();
    candidates.dedup();
    candidates
}

#[cfg(not(windows))]
const ABSOLUTE_LIKE_PATH_PATTERN: &str = r#"(?m)(?:^|\s)(/[^\s'"`]+|~/[^\s'"`]+)"#;
// Windows commands and their output also name drive paths (`C:\x`, `C:/x`).
#[cfg(windows)]
const ABSOLUTE_LIKE_PATH_PATTERN: &str =
    r#"(?m)(?:^|\s)(/[^\s'"`]+|~/[^\s'"`]+|[A-Za-z]:[\\/][^\s'"`]+)"#;

fn extract_absolute_like_paths(text: &str) -> Vec<String> {
    static PATH_RE: OnceLock<Regex> = OnceLock::new();
    let regex = PATH_RE.get_or_init(|| Regex::new(ABSOLUTE_LIKE_PATH_PATTERN).unwrap());
    regex
        .captures_iter(text)
        .filter_map(|caps| caps.get(1).map(|m| trim_path_token(m.as_str()).to_string()))
        .filter(|s| !s.is_empty())
        .collect()
}

fn trim_path_token(token: &str) -> &str {
    token.trim_end_matches([',', ';', ':', ')', ']', '}'])
}

fn expand_user(path: String) -> PathBuf {
    path.strip_prefix("~/")
        .and_then(|rest| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(rest)))
        .unwrap_or_else(|| PathBuf::from(path))
}

fn backup_path(path: &Path) -> PathBuf {
    path.with_extension("json.bak")
}

fn io_error(err: io::Error) -> ToolError {
    ToolError::ExecutionFailed(err.to_string())
}

fn absolute_path(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

fn normalized_path(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).or_else(|_| absolute_path(path))
}

fn comparable_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| absolute_path(path).unwrap_or_else(|_| path.into()))
}

fn is_tmp_hermes_path(path: &Path) -> bool {
    let parts: Vec<_> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    match parts.as_slice() {
        ["tmp", rest @ ..] | ["private", "tmp", rest @ ..] => {
            rest.first().is_some_and(|part| part.starts_with("hermes-"))
        }
        _ => false,
    }
}

fn age_days(timestamp: &str, now: Timestamp) -> Option<i64> {
    hermes_core::time::parse_rfc3339(timestamp).map(|dt| now.duration_since(dt).as_secs() / 86_400)
}

fn collect_pruned_dirs_postorder(home: &Path, current: &Path, dirs: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(current) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(rel) = path.strip_prefix(home) else {
            continue;
        };
        let name = path.file_name().and_then(|v| v.to_str()).unwrap_or("");
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            continue;
        }
        if rel.components().count() == 1 && PROTECTED_EMPTY_TOP_LEVEL.contains(&name) {
            continue;
        }
        if EMPTY_DIR_SWEEP_PRUNE_DIRS.contains(&name) {
            continue;
        }
        collect_pruned_dirs_postorder(home, &path, dirs);
        dirs.push(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn cleaner(tmp: &TempDir) -> DiskCleanup {
        let home = tmp.path().join(".reformed-agent");
        fs::create_dir_all(&home).unwrap();
        DiskCleanup::new(home)
    }

    #[test]
    fn guess_category_tracks_only_cron_output_subtree() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let cron_dir = cleaner.hermes_home().join("cron");
        fs::create_dir_all(&cron_dir).unwrap();
        let jobs = cron_dir.join("jobs.json");
        fs::write(&jobs, "[]").unwrap();
        let lock = cron_dir.join(".tick.lock");
        fs::write(&lock, "").unwrap();
        let output_dir = cron_dir.join("output/job-1");
        fs::create_dir_all(&output_dir).unwrap();
        let output = output_dir.join("run.md");
        fs::write(&output, "ok").unwrap();

        assert_eq!(cleaner.guess_category(&jobs), None);
        assert_eq!(cleaner.guess_category(&lock), None);
        assert_eq!(cleaner.guess_category(&output), Some("cron-output"));
    }

    #[test]
    fn remove_empty_dirs_skips_unreadable_directories() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let empty = cleaner.hermes_home().join("scratch_empty");
        fs::create_dir_all(&empty).unwrap();

        let removed = cleaner.remove_empty_dirs_with_reader(|_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });

        assert_eq!(removed, 0);
        assert!(empty.exists());
    }

    #[cfg(unix)]
    #[test]
    fn save_tracked_through_a_symlink_keeps_the_link() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let link = cleaner.tracked_file();
        let real = tmp.path().join("dotfiles").join("tracked.json");
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::write(&real, "[]\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let item = stale_item(&tmp.path().join("old.log"), "temp", 3);

        cleaner.save_tracked(std::slice::from_ref(&item)).unwrap();

        assert!(link.is_symlink(), "the tracked link was replaced");
        assert!(fs::read_to_string(&real).unwrap().contains("old.log"));
    }

    fn stale_item(path: &Path, category: &str, size: u64) -> TrackedItem {
        TrackedItem {
            path: path.to_string_lossy().to_string(),
            timestamp: hermes_core::time::rfc3339(
                Timestamp::now() - jiff::SignedDuration::from_hours(24 * 20),
            ),
            category: category.to_string(),
            size,
        }
    }

    #[test]
    fn track_refuses_the_credential_stores_and_token_sources() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let home = cleaner.hermes_home().to_path_buf();
        for name in [".env", "auth.json", "honcho.json", "mem0.json"] {
            fs::write(home.join(name), "{}").unwrap();
            assert!(
                !cleaner.track(&home.join(name), "test").unwrap(),
                "{name} tracked"
            );
        }
        let scratch = home.join("test_scratch.txt");
        fs::write(&scratch, "x").unwrap();
        assert!(cleaner.track(&scratch, "test").unwrap());

        assert_eq!(cleaner.quick().deleted, 1);
        for name in [".env", "auth.json", "honcho.json", "mem0.json"] {
            assert!(home.join(name).exists(), "{name} deleted");
        }
        assert!(!scratch.exists());
    }

    #[test]
    fn track_refuses_a_folder_that_is_or_holds_a_credential_path() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let home = cleaner.hermes_home().to_path_buf();
        fs::write(home.join(".env"), "KEY=1").unwrap();
        fs::create_dir_all(home.join("auth")).unwrap();
        fs::write(home.join("auth/tokens.json"), "{}").unwrap();
        fs::create_dir_all(home.join("hindsight")).unwrap();
        fs::write(home.join("hindsight/config.json"), "{}").unwrap();
        let scratch = home.join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        fs::write(scratch.join("out.txt"), "x").unwrap();

        for dir in [home.clone(), home.join("auth"), home.join("hindsight")] {
            let display = dir.display();
            assert!(!cleaner.track(&dir, "test").unwrap(), "{display} tracked");
        }
        assert!(cleaner.track(&scratch, "test").unwrap());

        assert_eq!(cleaner.quick().deleted, 1);
        assert!(!scratch.exists());
        assert!(home.join(".env").exists());
        assert!(home.join("auth/tokens.json").exists());
        assert!(home.join("hindsight/config.json").exists());
    }

    #[test]
    fn cleanup_keeps_another_profiles_stores() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let profiles = cleaner.hermes_home().join("profiles");
        let other = profiles.join("work");
        fs::create_dir_all(other.join("auth")).unwrap();
        fs::write(other.join(".env"), "KEY=1").unwrap();
        fs::write(other.join("auth/tokens.json"), "{}").unwrap();
        fs::write(other.join("mem0.json"), "{}").unwrap();
        fs::write(other.join("cache.txt"), "x").unwrap();

        assert!(!cleaner.track(&profiles, "test").unwrap());
        // As a tracked list written by hand would hold it.
        cleaner
            .save_tracked(&[stale_item(&profiles, "test", 1)])
            .unwrap();
        cleaner.quick();

        for kept in [".env", "auth/tokens.json", "mem0.json"] {
            assert!(other.join(kept).exists(), "{kept} deleted");
        }
        assert!(!other.join("cache.txt").exists());
    }

    #[test]
    fn quick_keeps_a_credential_path_in_a_tracked_folder() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let hindsight = cleaner.hermes_home().join("hindsight");
        fs::create_dir_all(&hindsight).unwrap();
        fs::write(hindsight.join("data.json"), "x").unwrap();
        fs::write(hindsight.join("config.json"), "{}").unwrap();
        // `track` refuses the folder, but the tracked list is a writable file.
        cleaner
            .save_tracked(&[stale_item(&hindsight, "test", 1)])
            .unwrap();

        cleaner.quick();

        assert!(hindsight.join("config.json").exists());
        assert!(!hindsight.join("data.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn quick_keeps_a_file_a_store_links_to_after_tracking() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let scratch = cleaner.hermes_home().join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        fs::write(scratch.join("out.txt"), "x").unwrap();
        fs::write(scratch.join("kept.json"), "{}").unwrap();
        assert!(cleaner.track(&scratch, "test").unwrap());
        std::os::unix::fs::symlink(
            scratch.join("kept.json"),
            cleaner.hermes_home().join("mem0.json"),
        )
        .unwrap();

        cleaner.quick();

        assert!(scratch.join("kept.json").exists());
        assert!(!scratch.join("out.txt").exists());
    }

    #[test]
    fn quick_keeps_tracked_credential_and_outside_paths() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let env = cleaner.hermes_home().join(".env");
        let outside = tmp.path().join("notes.txt");
        fs::write(&env, "KEY=1").unwrap();
        fs::write(&outside, "x").unwrap();
        // As a tracked list written by hand, or by a file tool, would hold them.
        cleaner
            .save_tracked(&[stale_item(&env, "test", 5), stale_item(&outside, "test", 1)])
            .unwrap();

        assert_eq!(cleaner.quick().deleted, 0);
        assert!(env.exists());
        assert!(outside.exists());
    }

    #[test]
    fn track_and_quick_judge_a_large_folder_without_judging_each_file() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let scratch = cleaner.hermes_home().join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        for index in 0..2000 {
            fs::write(scratch.join(format!("{index}.tmp")), "x").unwrap();
        }

        let before = crate::credential_guard::guard_calls();
        assert!(cleaner.track(&scratch, "test").unwrap());
        cleaner.quick();
        let calls = crate::credential_guard::guard_calls() - before;

        assert!(!scratch.exists());
        assert!(calls < 20, "{calls} path judgements for 2000 files");
    }

    #[test]
    fn quick_keeps_a_tracked_entry_naming_the_hermes_home() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let home = cleaner.hermes_home().to_path_buf();
        fs::write(home.join("memory_store.db"), "x").unwrap();
        cleaner
            .save_tracked(&[stale_item(&home, "test", 5)])
            .unwrap();

        assert_eq!(cleaner.quick().deleted, 0);
        assert!(home.join("memory_store.db").exists());
    }

    #[test]
    fn quick_skips_stale_cron_output_jobs_json_and_drops_tracking() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let cron_dir = cleaner.hermes_home().join("cron");
        fs::create_dir_all(&cron_dir).unwrap();
        let jobs = cron_dir.join("jobs.json");
        fs::write(&jobs, "{\"jobs\":[]}").unwrap();
        cleaner
            .save_tracked(&[stale_item(&jobs, "cron-output", 123)])
            .unwrap();

        let summary = cleaner.quick();

        assert_eq!(summary.deleted, 0);
        assert!(jobs.exists(), "cron/jobs.json must never be deleted");
        assert!(cleaner.load_tracked().is_empty());
    }

    #[test]
    fn quick_skips_stale_cron_output_cron_dir_and_drops_tracking() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let cron_dir = cleaner.hermes_home().join("cron");
        let output_dir = cron_dir.join("output/job-1");
        fs::create_dir_all(&output_dir).unwrap();
        fs::write(output_dir.join("run.md"), "x").unwrap();
        cleaner
            .save_tracked(&[stale_item(&cron_dir, "cron-output", 0)])
            .unwrap();

        let summary = cleaner.quick();

        assert_eq!(summary.deleted, 0);
        assert!(cron_dir.exists(), "cron/ control-plane dir must remain");
        assert!(cleaner.load_tracked().is_empty());
    }

    #[test]
    fn quick_skips_protected_cron_path_even_with_auto_delete_category() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let cron_dir = cleaner.hermes_home().join("cron");
        fs::create_dir_all(&cron_dir).unwrap();
        let tick_lock = cron_dir.join(".tick.lock");
        fs::write(&tick_lock, "").unwrap();
        cleaner
            .save_tracked(&[stale_item(&tick_lock, "test", 0)])
            .unwrap();

        let summary = cleaner.quick();

        assert_eq!(summary.deleted, 0);
        assert!(tick_lock.exists(), ".tick.lock must never be deleted");
        assert!(cleaner.load_tracked().is_empty());
    }

    #[test]
    fn dry_run_omits_stale_cron_output_control_plane_entries() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let cron_dir = cleaner.hermes_home().join("cron");
        fs::create_dir_all(&cron_dir).unwrap();
        let jobs = cron_dir.join("jobs.json");
        fs::write(&jobs, "[]").unwrap();
        cleaner
            .save_tracked(&[stale_item(&jobs, "cron-output", 123)])
            .unwrap();

        let (auto, prompt) = cleaner.dry_run();

        assert!(auto.is_empty());
        assert!(prompt.is_empty());
    }

    #[test]
    fn quick_deletes_legitimate_old_cron_output() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let output_dir = cleaner.hermes_home().join("cron/output/job-1");
        fs::create_dir_all(&output_dir).unwrap();
        let run_md = output_dir.join("run.md");
        fs::write(&run_md, "x").unwrap();
        cleaner
            .save_tracked(&[stale_item(&run_md, "cron-output", 10)])
            .unwrap();

        let summary = cleaner.quick();

        assert_eq!(summary.deleted, 1);
        assert!(!run_md.exists());
    }

    #[test]
    fn track_then_quick_deletes_test_file() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let path = cleaner.hermes_home().join("test_cleanup.rs");
        fs::write(&path, "x").unwrap();

        assert!(cleaner.track(&path, "test").unwrap());
        let summary = cleaner.quick();

        assert_eq!(summary.deleted, 1);
        assert!(!path.exists());
    }

    #[test]
    fn quick_preserves_protected_top_level_dirs() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        for dir in ["logs", "memories", "sessions", "cron", "cache"] {
            fs::create_dir_all(cleaner.hermes_home().join(dir)).unwrap();
        }

        cleaner.quick();

        for dir in ["logs", "memories", "sessions", "cron", "cache"] {
            assert!(
                cleaner.hermes_home().join(dir).exists(),
                "{dir} should remain"
            );
        }
    }

    #[test]
    fn quick_does_not_descend_into_protected_or_pruned_trees() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let protected_empty = cleaner
            .hermes_home()
            .join("hermes-agent/node_modules/pkg/empty");
        fs::create_dir_all(&protected_empty).unwrap();

        cleaner.quick();

        assert!(
            protected_empty.exists(),
            "empty dirs under protected checkout/dependency trees must remain untouched"
        );
    }

    #[test]
    fn quick_removes_empty_dirs_in_managed_subtrees() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let managed_empty = cleaner.hermes_home().join("scratch/nested/empty");
        fs::create_dir_all(&managed_empty).unwrap();

        let summary = cleaner.quick();

        assert!(summary.empty_dirs >= 3);
        assert!(!cleaner.hermes_home().join("scratch").exists());
    }

    #[test]
    fn auto_tracker_tracks_write_file_and_session_end_deletes_test() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let tracker = DiskCleanupAutoTracker::new(cleaner.clone());
        let path = cleaner.hermes_home().join("test_created.rs");
        fs::write(&path, "x").unwrap();

        tracker.post_tool_call_success(
            "write_file",
            &json!({"path": path.to_string_lossy()}),
            "ok",
        );
        let tracked = cleaner.load_tracked();
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].category, "test");

        let summary = tracker.on_session_end().unwrap();
        assert_eq!(summary.deleted, 1);
        assert!(!path.exists());
    }

    #[test]
    fn auto_tracker_extracts_terminal_output_paths() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let tracker = DiskCleanupAutoTracker::new(cleaner.clone());
        let path = cleaner.hermes_home().join("tmp_created.log");
        fs::write(&path, "x").unwrap();

        tracker.post_tool_call_success(
            "terminal",
            &json!({"command": format!("touch {}", path.display())}),
            &format!("created {}\n", path.display()),
        );

        let tracked = cleaner.load_tracked();
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].category, "test");
    }

    #[cfg(windows)]
    #[test]
    fn terminal_path_extraction_reads_windows_drive_paths_only() {
        assert_eq!(
            extract_absolute_like_paths(r"rm C:\h\tmp_a.log; touch D:/h/tmp_b.log C:rel\tmp_c.log"),
            [r"C:\h\tmp_a.log", "D:/h/tmp_b.log"]
        );
    }

    #[tokio::test]
    async fn handler_tracks_and_forgets() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let handler = DiskCleanupHandler::new(cleaner.clone());
        let path = cleaner.hermes_home().join("a.tmp");
        fs::write(&path, "x").unwrap();

        let out = handler
            .execute(json!({
                "action": "track",
                "path": path.to_string_lossy(),
                "category": "temp",
            }))
            .await
            .unwrap();
        assert!(out.contains(r#""tracked":true"#));

        let out = handler
            .execute(json!({
                "action": "forget",
                "path": path.to_string_lossy(),
            }))
            .await
            .unwrap();
        assert!(out.contains(r#""removed":1"#));
    }

    #[test]
    fn cleanup_edge_cases_cover_guess_deep_empty_remove_and_error_paths() {
        let tmp = TempDir::new().unwrap();
        let cleaner = cleaner(&tmp);
        let home = cleaner.hermes_home().to_path_buf();

        // Guess category falling through home prefix to filename prefix.
        let scratch = home.join("scratch/test_probe.log");
        fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        fs::write(&scratch, "x").unwrap();
        assert_eq!(cleaner.guess_category(&scratch), Some("test"));

        // Slash deep with no prompt-requiring entries.
        let deep_out = handle_slash_args(&cleaner, &["deep"]);
        assert!(deep_out.contains("[disk-cleanup] Cleaned"));

        // remove_unguarded removing an empty directory that holds a non-existent protected path.
        let empty_holder = home.join("profiles");
        fs::create_dir_all(&empty_holder).unwrap();
        let protected = ProtectedPaths::current().and_hermes_home(&empty_holder);
        cleaner
            .remove_unguarded(&empty_holder, &protected)
            .expect("empty holder removed");
        assert!(!empty_holder.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = home.join("locked_dir");
            fs::create_dir_all(&locked).unwrap();
            let probe = locked.join("probe.txt");
            fs::write(&probe, "p").unwrap();
            let trapped = locked.join("test_trapped.txt");
            fs::write(&trapped, "x").unwrap();
            assert!(cleaner.track(&trapped, "test").unwrap());
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
            let enforced = fs::remove_file(&probe).is_err();
            let summary = cleaner.quick();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(summary.errors.len(), usize::from(enforced));
            assert_eq!(trapped.exists(), enforced);
        }
    }
}

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "disk_cleanup_coverage_gen.rs"]
mod coverage_gen;
